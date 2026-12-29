//! Measuring and (guarded) deletion. No UI and no knowledge of specific apps.
use crate::fsx::{self, Stat};
use crate::sys;
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::ffi::{CString, OsStr, OsString};
use std::fs;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::FileExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

pub const MIB: u64 = 1 << 20;
pub const TEMP_ROOTS: [&str; 2] = ["/tmp", "/var/tmp"];

/// Never deletable themselves, nor is any folder that contains one of them.
const PROTECTED: &[&str] = &[
    "Desktop", "Documents", "Downloads", "Music", "Pictures", "Videos", "Public", "Templates", "Work", "Media",
    "Applications", "AppImages", ".cache", ".config", ".local", ".local/bin", ".local/lib", ".local/opt",
    ".local/share", ".local/state", ".local/share/applications", ".local/share/Trash", ".local/share/Trash/files",
    ".local/share/Trash/info", ".local/share/Steam", ".local/share/flatpak", ".local/share/claude", ".mozilla",
    ".thunderbird", ".var", ".var/app", ".claude", ".bashrc", ".profile", ".steam",
];
/// Nothing inside these is ever touched.
const SECRET: &[&str] = &[".ssh", ".gnupg", ".password-store", ".pki", ".local/share/keyrings", ".local/share/kwalletd"];

static HOME: OnceLock<PathBuf> = OnceLock::new();

pub fn home() -> &'static Path {
    HOME.get_or_init(|| {
        let h = sys::home_from_env();
        realpath(&h).unwrap_or(h)
    })
}

pub fn h(rel: &str) -> PathBuf {
    home().join(rel)
}

pub fn state() -> PathBuf {
    h(".local/state/cleanmaster")
}

// ---------------------------------------------------------------- text

pub fn human(n: u64) -> String {
    let mut x = n as f64;
    for unit in ["B", "K", "M", "G"] {
        if x < 1024.0 {
            return if unit == "B" || unit == "K" { format!("{x:.0}{unit}") } else { format!("{x:.1}{unit}") };
        }
        x /= 1024.0;
    }
    format!("{x:.1}T")
}

pub fn human_or(n: Option<u64>) -> String {
    n.map_or("?".into(), human)
}

fn printable(c: char) -> bool {
    !(c.is_control() || (c.is_whitespace() && c != ' ')
        || matches!(c as u32, 0xAD | 0x600..=0x605 | 0x61C | 0x6DD | 0x70F | 0x180E | 0x200B..=0x200F
            | 0x2028..=0x202E | 0x2060..=0x206F | 0xE000..=0xF8FF | 0xFEFF | 0xFFF9..=0xFFFB | 0xE0000..=0x10FFFF))
}

/// Text that is safe to print: no control or direction characters.
pub fn clean(s: &str) -> String {
    s.chars().map(|c| if printable(c) { c } else { '?' }).collect()
}

/// A file name or path for people to read; bytes that are not UTF-8 become '?'.
pub fn show(p: impl AsRef<OsStr>) -> String {
    let mut out = String::new();
    for chunk in p.as_ref().as_bytes().utf8_chunks() {
        out.push_str(&clean(chunk.valid()));
        out.extend(chunk.invalid().iter().map(|_| '?'));
    }
    out
}

pub fn name(p: &Path) -> &OsStr {
    p.file_name().unwrap_or_default()
}

pub fn short(p: &Path) -> String {
    match p.strip_prefix(home()) {
        Ok(rest) if !rest.as_os_str().is_empty() => format!("~/{}", show(rest)),
        _ => show(p),
    }
}

/// An I/O error without Rust's "(os error N)".
pub fn why(e: &io::Error) -> String {
    let s = e.to_string();
    s.split(" (os error").next().unwrap_or(&s).to_string()
}

// ---------------------------------------------------------------- paths

/// Strictly below `root`.
pub fn inside(path: &Path, root: &Path) -> bool {
    path != root && path.starts_with(root)
}

/// Absolute, with `.` and `..` folded away as text (like Python's abspath).
pub fn abspath(path: &Path) -> io::Result<PathBuf> {
    let full = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir()?.join(path) };
    let mut out = PathBuf::from("/");
    for c in full.components() {
        match c {
            Component::Normal(n) => out.push(n),
            Component::ParentDir => {
                out.pop();
            }
            _ => {}
        }
    }
    Ok(out)
}

/// Resolve every symlink; parts that do not exist are kept as they are.
pub fn realpath(path: &Path) -> io::Result<PathBuf> {
    let full = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir()?.join(path) };
    let split = |p: &Path| p.components().rev().filter_map(|c| match c {
        Component::Normal(n) => Some(n.to_os_string()),
        Component::ParentDir => Some("..".into()),
        _ => None,
    }).collect::<Vec<OsString>>();
    let (mut todo, mut out, mut links) = (split(&full), PathBuf::from("/"), 0);
    while let Some(part) = todo.pop() {
        if part == ".." {
            out.pop();
            continue;
        }
        out.push(&part);
        if let Ok(target) = fs::read_link(&out) {
            links += 1;
            if links > 40 {
                return Err(io::Error::from_raw_os_error(libc::ELOOP));
            }
            out.pop();
            if target.is_absolute() {
                out = PathBuf::from("/");
            }
            todo.extend(split(&target));
        }
    }
    Ok(out)
}

/// Folders from ~/.config/user-dirs.dirs (XDG_..._DIR="$HOME/...").
pub fn user_dirs() -> Vec<PathBuf> {
    let text = fs::read(h(".config/user-dirs.dirs")).unwrap_or_default();
    text.split(|&b| b == b'\n').filter_map(|line| {
        let eq = line.iter().position(|&b| b == b'=')?;
        let (var, value) = (&line[..eq], &line[eq + 1..]);
        if !var.starts_with(b"XDG_") || !var.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_') {
            return None;
        }
        let value = value.strip_prefix(b"\"")?;
        let value = &value[..value.iter().rposition(|&b| b == b'"')?];
        let mut full = Vec::new();
        let mut rest = value;
        while let Some(at) = rest.windows(5).position(|w| w == b"$HOME") {
            full.extend_from_slice(&rest[..at]);
            full.extend_from_slice(home().as_os_str().as_bytes());
            rest = &rest[at + 5..];
        }
        full.extend_from_slice(rest);
        (!value.is_empty()).then(|| PathBuf::from(OsString::from_vec(full)))
    }).collect()
}

pub fn parse_mounts(info: &[u8]) -> Vec<PathBuf> {
    info.split(|&b| b == b'\n').filter_map(|line| {
        let field = line.split(|&b| b == b' ').nth(4)?;
        let (mut out, mut i) = (Vec::new(), 0);
        while i < field.len() {
            let octal = (field[i] == b'\\').then(|| field.get(i + 1..i + 4)).flatten()
                .and_then(|d| u8::from_str_radix(std::str::from_utf8(d).ok()?, 8).ok());
            out.push(octal.unwrap_or(field[i]));
            i += if octal.is_some() { 4 } else { 1 };
        }
        Some(PathBuf::from(OsString::from_vec(out)))
    }).collect()
}

#[derive(Debug)]
pub enum Refuse {
    Refused(String),
    Io(PathBuf, io::Error),
}

impl std::fmt::Display for Refuse {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Refuse::Refused(s) => f.write_str(s),
            Refuse::Io(p, e) => write!(f, "{}: {}", show(p), why(e)),
        }
    }
}

/// Return the canonical path if it may be deleted; refuse otherwise.
pub fn guard(path: &Path) -> Result<PathBuf, Refuse> {
    let no = |why: &str| Err(Refuse::Refused(format!("{}: {why}", show(path))));
    let io = |e| Refuse::Io(path.to_path_buf(), e);
    let given = abspath(path).map_err(io)?;
    let (Some(dir), Some(last)) = (given.parent(), given.file_name()) else {
        return no("outside the home and temp folders");
    };
    let full = realpath(dir).map_err(io)?.join(last);
    let roots = [home(), Path::new(TEMP_ROOTS[0]), Path::new(TEMP_ROOTS[1])];
    if !home().is_absolute() || !roots.iter().any(|r| inside(&full, r)) {
        return no(if full != given { "leads outside the home folder through a symlink" }
                  else { "outside the home and temp folders" });
    }
    if SECRET.iter().map(|s| h(s)).any(|s| full.starts_with(&s) || s.starts_with(&full)) {
        return no("holds keys or passwords");
    }
    if PROTECTED.iter().map(|p| h(p)).chain(user_dirs()).any(|p| p.starts_with(&full)) {
        return no("protected folder");
    }
    let Ok(mounts) = fs::read("/proc/self/mountinfo") else { return no("cannot tell what is mounted") };
    if parse_mounts(&mounts).iter().any(|m| m.starts_with(&full)) {
        return no("something is mounted there");
    }
    if fsx::lstat(&full).map_err(io)?.uid != sys::uid() {
        return no("owned by another user");
    }
    Ok(full)
}

/// Permanently delete one path. Symlinks are unlinked, never followed. Returns what went wrong.
pub fn delete(path: &Path) -> Vec<String> {
    let mut errors = Vec::new();
    let full = match guard(path) {
        Ok(p) => p,
        Err(Refuse::Io(_, e)) if e.kind() == io::ErrorKind::NotFound => return errors,
        Err(e) => return vec![e.to_string()],
    };
    delete_guarded(&full, &mut errors);
    errors
}

pub(crate) fn delete_guarded(full: &Path, errors: &mut Vec<String>) {
    // Work from a handle on the parent folder that was opened without following any symlink, so a folder that is
    // swapped after the guard looked cannot redirect the deletion.
    let step = || -> io::Result<(OwnedFd, CString, Stat)> {
        let dir = fsx::open_canonical(full.parent().unwrap())?;
        let last = fsx::cstr(name(full))?;
        let st = fsx::stat_at(dir.as_raw_fd(), &last)?;
        Ok((dir, last, st))
    };
    match step() {
        Ok((_, _, st)) if st.uid != sys::uid() => errors.push(format!("{}: owned by another user", show(full))),
        Ok((dir, last, st)) if st.is_dir() => remove_dir(&dir, &last, full, &st, errors),
        Ok((dir, last, _)) => note(fsx::unlink_at(&dir, &last, false), full, errors),
        Err(e) => note(Err(e), full, errors),
    }
}

/// Something that is already gone is not an error.
fn note(r: io::Result<()>, path: &Path, errors: &mut Vec<String>) {
    match r {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => errors.push(format!("{}: something is mounted there", show(path))),
        Err(e) => errors.push(format!("{}: {}", show(path), why(&e))),
        Ok(()) => {}
    }
}

pub(crate) fn remove_dir(parent: &OwnedFd, last: &CString, path: &Path, seen: &Stat, errors: &mut Vec<String>) {
    let mut names = Vec::new();
    let mut open = || -> io::Result<OwnedFd> {
        let dir = fsx::open_child(parent, last)?;
        if fsx::fstat(&dir)?.key() != seen.key() {
            return Err(io::Error::other("replaced while it was being deleted"));
        }
        fsx::list(&dir, |n| names.push(n.to_owned()))?;
        Ok(dir)
    };
    let dir = match open() {
        Ok(d) => d,
        Err(e) => return note(Err(e), path, errors),
    };
    let before = errors.len();
    for n in &names {
        if sys::interrupted() {
            return;
        }
        let child = || path.join(OsStr::from_bytes(n.as_bytes()));
        match fsx::stat_at(dir.as_raw_fd(), n) {
            Ok(st) if st.is_dir() => remove_dir(&dir, n, &child(), &st, errors),
            Ok(_) => match fsx::unlink_at(&dir, n, false) {
                Ok(()) => {}
                e => note(e, &child(), errors),
            },
            Err(e) => note(Err(e), &child(), errors),
        }
    }
    drop(dir);
    // "Directory not empty" is only news if nothing inside was reported
    match fsx::unlink_at(parent, last, true) {
        Err(e) if e.raw_os_error() == Some(libc::ENOTEMPTY) && errors.len() > before => {}
        r => note(r, path, errors),
    }
}

/// Move to the desktop Trash (undoable). Returns what went wrong.
pub fn trash(path: &Path) -> Vec<String> {
    let full = match guard(path) {
        Ok(p) => p,
        Err(e) => return vec![e.to_string()],
    };
    let failed = |text: &str| vec![if text.trim().is_empty() { format!("{}: could not move to Trash", show(path)) }
                                   else { clean(text.trim()) }];
    match Command::new("gio").args(["trash", "--"]).arg(&full).stdin(Stdio::null()).output() {
        Err(e) => failed(&format!("gio: {}", why(&e))),
        Ok(o) if !o.status.success() || fsx::lstat(&full).is_ok() => failed(&String::from_utf8_lossy(&o.stderr)),
        Ok(_) => vec![],
    }
}

/// Replace `copy` by a hard link to `keep`: both names stay, the data is stored once.
pub fn link_copy(keep: &Path, copy: &Path) -> Vec<String> {
    link_copy_with(keep, copy, || ())
}

/// `pause` runs between the comparison and the final check (for the tests).
pub fn link_copy_with(keep: &Path, copy: &Path, pause: impl FnOnce()) -> Vec<String> {
    let work = || -> Result<(), String> {
        let keep = guard(keep).map_err(|e| e.to_string())?;
        let copy = guard(copy).map_err(|e| e.to_string())?;
        let bad = |p: &Path, e: &io::Error| format!("{}: {}", show(p), why(e));
        let stat = |p: &Path| fsx::lstat(p).map_err(|e| bad(p, &e));
        let (k0, c0) = (stat(&keep)?, stat(&copy)?);
        if !c0.is_file() || !k0.is_file() {
            return Err(format!("{}: not a regular file", show(&copy)));
        }
        if c0.dev != k0.dev {
            return Err(format!("{}: on another disk", show(&copy)));
        }
        if c0.ino == k0.ino {
            return Ok(()); // already stored once; rename() would leave the temporary name behind
        }
        let same = |a: &Stat, b: &Stat| (a.key(), a.mtime, a.len) == (b.key(), b.mtime, b.len);
        let (a, b) = (fsx::open_file(&keep).map_err(|e| bad(&keep, &e))?, fsx::open_file(&copy).map_err(|e| bad(&copy, &e))?);
        let opened = |f: &fs::File, st: &Stat| fsx::fstat(f).is_ok_and(|now| same(&now, st));
        if !opened(&a, &k0) || !opened(&b, &c0) || k0.len != c0.len || !same_bytes(&a, &b).map_err(|e| bad(&copy, &e))? {
            return Err(format!("{}: no longer identical", show(&copy)));
        }
        pause();
        let mut temp = copy.clone().into_os_string();
        temp.push(format!(".cleanmaster-{}", std::process::id()));
        let temp = PathBuf::from(temp);
        fs::hard_link(&keep, &temp).map_err(|e| bad(&copy, &e))?;
        // the link must be the very file that was compared, and neither may have changed since
        let ok = stat(&temp).is_ok_and(|n| same(&n, &k0)) && stat(&copy).is_ok_and(|n| same(&n, &c0));
        let done = if ok { fs::rename(&temp, &copy).map_err(|e| bad(&copy, &e)) } // atomic: the name never disappears
                   else { Err(format!("{}: changed while it was compared", show(&copy))) };
        if done.is_err() {
            let _ = fs::remove_file(&temp);
        }
        done
    };
    work().err().into_iter().collect()
}

fn same_bytes(a: &fs::File, b: &fs::File) -> io::Result<bool> {
    let (mut x, mut y, mut at) = (vec![0; 1 << 20], vec![0; 1 << 20], 0u64);
    loop {
        let n = a.read_at(&mut x, at)?;
        if n == 0 {
            return Ok(b.read_at(&mut y, at)? == 0);
        }
        match b.read_exact_at(&mut y[..n], at) {
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
            r => r?,
        }
        if x[..n] != y[..n] {
            return Ok(false);
        }
        at += n as u64;
    }
}

/// Append to the history. `path` keeps its exact bytes, except that control characters cannot forge a line.
pub fn log(text: &str, path: Option<&Path>, tail: &str) {
    let write = || -> io::Result<()> {
        fs::create_dir_all(state())?;
        let (day, time) = sys::local(sys::now() as i64);
        let mut line = format!("{day} {time}  {text}").into_bytes();
        line.extend(path.map_or(&b""[..], |p| p.as_os_str().as_bytes()));
        line.extend(tail.as_bytes());
        line.iter_mut().filter(|b| b.is_ascii_control()).for_each(|b| *b = b'?');
        line.push(b'\n');
        fs::OpenOptions::new().create(true).append(true).open(state().join("history.log"))?.write_all(&line)
    };
    if let Err(e) = write() {
        crate::say!("  (could not write the history log: {})", why(&e));
    }
}

// ---------------------------------------------------------------- measuring

/// Picks files by (folder, name, is it a symlink).
pub type Want = fn(&[u8], &[u8], bool) -> bool;

struct Sum {
    total: AtomicU64,
    /// (dev, ino) -> names seen, links it has, bytes
    linked: Mutex<HashMap<(u64, u64), (u64, u64, u64)>>,
    want: Option<Want>,
}

impl Sum {
    fn wants(&self, dir: &[u8], name: &[u8], st: &Stat) -> bool {
        self.want.is_none_or(|w| !st.is_dir() && w(dir, name, st.is_link()))
    }
    fn link(&self, st: &Stat) {
        let mut all = self.linked.lock().unwrap();
        let e = all.entry(st.key()).or_default();
        *e = (e.0 + 1, st.nlink, st.alloc);
    }
}

fn sum_dir<'s>(sum: &'s Sum, scope: &rayon::Scope<'s>, path: PathBuf, dev: u64) {
    let Ok(dir) = fsx::open_dir(&path) else { return };
    let (mut total, mut links) = (0, Vec::new());
    let _ = fsx::list(&dir, |n| {
        let Ok(st) = fsx::stat_at(dir.as_raw_fd(), n) else { return };
        if st.is_dir() {
            if st.dev != dev {
                return;
            }
            let sub = path.join(OsStr::from_bytes(n.to_bytes()));
            scope.spawn(move |s| sum_dir(sum, s, sub, dev));
        }
        if sum.wants(path.as_os_str().as_bytes(), n.to_bytes(), &st) {
            if st.nlink > 1 && !st.is_dir() {
                links.push(st);
            } else {
                total += st.alloc;
            }
        }
    });
    sum.total.fetch_add(total, Ordering::Relaxed);
    links.iter().for_each(|st| sum.link(st));
}

/// Bytes that deleting `paths` would really free, walked in parallel.
///
/// Uses allocated blocks, stays on one filesystem, and leaves out files that are hard-linked from somewhere else
/// (uv links its cache into venvs, so a plain `du` over-promises).
pub fn measure<P: AsRef<Path>>(paths: &[P], want: Option<Want>) -> u64 {
    let sum = Sum { total: AtomicU64::new(0), linked: Mutex::default(), want };
    rayon::in_place_scope(|scope| {
        for p in paths.iter().map(AsRef::as_ref) {
            let Ok(st) = fsx::lstat(p) else { continue };
            if st.is_dir() {
                let (sum, p) = (&sum, p.to_path_buf());
                scope.spawn(move |s| sum_dir(sum, s, p, st.dev));
            }
            let dir = p.parent().map_or(&b""[..], |d| d.as_os_str().as_bytes());
            if sum.wants(dir, name(p).as_bytes(), &st) {
                if st.nlink > 1 && !st.is_dir() {
                    sum.link(&st);
                } else {
                    sum.total.fetch_add(st.alloc, Ordering::Relaxed);
                }
            }
        }
    });
    let linked = sum.linked.into_inner().unwrap();
    sum.total.into_inner() + linked.values().filter(|(seen, links, _)| seen >= links).map(|l| l.2).sum::<u64>()
}

// ---------------------------------------------------------------- what is in use

pub type Opened = HashSet<PathBuf>;

/// Every file, working directory and program that a readable process currently holds.
pub fn open_paths() -> Opened {
    let pids: Vec<PathBuf> = fs::read_dir("/proc").into_iter().flatten().flatten()
        .filter(|e| e.file_name().as_bytes().iter().all(u8::is_ascii_digit)).map(|e| e.path()).collect();
    pids.par_iter().flat_map_iter(|base| {
        let fds = fs::read_dir(base.join("fd")).into_iter().flatten().flatten().map(|e| e.path());
        [base.join("cwd"), base.join("exe")].into_iter().chain(fds).filter_map(|link| {
            let t = fs::read_link(link).ok()?;
            let b = t.as_os_str().as_bytes();
            if !b.starts_with(b"/") || b.starts_with(b"/dev/") || b.starts_with(b"/proc/") {
                return None;
            }
            Some(match b.strip_suffix(b" (deleted)") {
                Some(cut) => OsStr::from_bytes(cut).into(),
                None => t,
            })
        })
    }).collect()
}

pub fn in_use<P: AsRef<Path>>(roots: &[P], opened: &Opened) -> bool {
    roots.iter().any(|r| {
        let r = realpath(r.as_ref()).unwrap_or_else(|_| r.as_ref().to_path_buf());
        opened.iter().any(|o| o.starts_with(&r))
    })
}

/// True if it is ours, unused, and nothing inside it was changed in `days` days.
///
/// ctime is checked as well as mtime because unpacked files often keep an old mtime. Anything with a socket or
/// pipe inside is treated as live, and so is anything that cannot be read.
pub fn stale(path: &Path, days: f64, opened: &Opened) -> bool {
    let cutoff = sys::now() - days * 86400.0;
    let secs = |t: fsx::Time| t.0 as f64 + t.1 as f64 * 1e-9;
    let quiet = |st: &Stat| secs(st.mtime).max(secs(st.ctime)) <= cutoff && !st.is_live();
    let look = || -> io::Result<bool> {
        let st = fsx::lstat(path)?;
        if st.uid != sys::uid() || in_use(&[path], opened) || !quiet(&st) {
            return Ok(false);
        }
        let mut stack = if st.is_dir() { vec![path.to_path_buf()] } else { vec![] };
        while let Some(d) = stack.pop() {
            let dir = fsx::open_dir(&d)?;
            let mut result = Ok(true);
            fsx::list(&dir, |n| {
                if !matches!(result, Ok(true)) {
                    return;
                }
                result = fsx::stat_at(dir.as_raw_fd(), n).map(|st| {
                    if st.is_dir() {
                        stack.push(d.join(OsStr::from_bytes(n.to_bytes())));
                    }
                    quiet(&st)
                });
            })?;
            if !result? {
                return Ok(false);
            }
        }
        Ok(true)
    };
    look().unwrap_or(false)
}

// ---------------------------------------------------------------- finding things

/// Entries of real folders; a symlinked folder is ignored.
pub fn contents(dirs: &[PathBuf]) -> Vec<PathBuf> {
    dirs.iter().filter(|d| fsx::lstat(d).is_ok_and(|s| s.is_dir()))
        .flat_map(|d| fs::read_dir(d).into_iter().flatten().flatten().map(|e| e.path())).collect()
}

/// One path component against a pattern in which only `*` is special; `*` does not match a leading dot.
fn fits(name: &[u8], pattern: &[u8]) -> bool {
    fn at(n: &[u8], p: &[u8]) -> bool {
        match p.first() {
            None => n.is_empty(),
            Some(b'*') => (0..=n.len()).any(|i| at(&n[i..], &p[1..])),
            Some(c) => n.first() == Some(c) && at(&n[1..], &p[1..]),
        }
    }
    (!name.starts_with(b".") || pattern.starts_with(b".")) && at(name, pattern)
}

/// Paths below `dir` that match, sorted. `dir` itself is taken literally.
pub fn glob(dir: &Path, pattern: &str) -> Vec<PathBuf> {
    let mut found = vec![dir.to_path_buf()];
    for part in pattern.split('/') {
        found = if part.contains('*') {
            found.iter().flat_map(|d| fs::read_dir(d).into_iter().flatten().flatten())
                .filter(|e| fits(e.file_name().as_bytes(), part.as_bytes())).map(|e| e.path()).collect()
        } else {
            found.into_iter().map(|d| d.join(part)).filter(|p| fsx::lstat(p).is_ok()).collect()
        };
    }
    found.sort_by(|a, b| a.as_os_str().cmp(b.as_os_str()));
    found
}

/// Like `glob`, without symlinks.
pub fn existing(dir: &Path, pattern: &str) -> Vec<PathBuf> {
    glob(dir, pattern).into_iter().filter(|p| fsx::lstat(p).is_ok_and(|s| !s.is_link())).collect()
}
