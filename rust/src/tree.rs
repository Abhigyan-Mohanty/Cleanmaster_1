//! Whole-tree scan: one parallel pass that feeds the Explore, Big files, Duplicates, Dev junk and Map views.
use crate::engine::{home, inside, MIB};
use crate::fsx::{self, Time};
use rayon::prelude::*;
use std::ffi::OsStr;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const ALWAYS_JUNK: [&str; 4] = ["__pycache__", ".pytest_cache", ".mypy_cache", ".ruff_cache"];
/// Files whose presence proves what the folder next to them is; bit n of a mask stands for PROOF[n].
const PROOF: [&str; 12] = ["package.json", "Cargo.toml", "pom.xml", "platformio.ini", "build.gradle", "build.gradle.kts",
    "settings.gradle", "pubspec.yaml", "project.godot", "tox.ini", "pyproject.toml", "build.zig"];
/// folder name -> files next to it that prove it is generated
const BY_SIBLING: [(&str, &[&str]); 13] = [
    ("node_modules", &["package.json"]), (".next", &["package.json"]), (".nuxt", &["package.json"]),
    (".parcel-cache", &["package.json"]), (".turbo", &["package.json"]), ("target", &["Cargo.toml", "pom.xml"]),
    (".pio", &["platformio.ini"]), (".gradle", &["build.gradle", "build.gradle.kts", "settings.gradle"]),
    (".dart_tool", &["pubspec.yaml"]), (".godot", &["project.godot"]), (".tox", &["tox.ini", "pyproject.toml"]),
    (".zig-cache", &["build.zig"]), ("zig-cache", &["build.zig"])];
/// folder name -> file inside it that proves it is generated
const BY_CONTENT: [(&str, &str); 6] = [(".venv", "pyvenv.cfg"), ("venv", "pyvenv.cfg"), ("env", "pyvenv.cfg"),
    ("build", "CMakeCache.txt"), ("cmake-build-debug", "CMakeCache.txt"), ("cmake-build-release", "CMakeCache.txt")];

pub fn always_junk(name: &OsStr) -> bool {
    ALWAYS_JUNK.iter().any(|j| name == *j)
}

fn proof(name: &[u8]) -> u32 {
    PROOF.iter().position(|p| p.as_bytes() == name).map_or(0, |n| 1 << n)
}

fn artifact(name: &[u8], siblings: u32, path: &Path) -> bool {
    if always_junk(OsStr::from_bytes(name)) {
        return true;
    }
    if let Some((_, proofs)) = BY_SIBLING.iter().find(|b| b.0.as_bytes() == name) {
        return proofs.iter().any(|p| siblings & proof(p.as_bytes()) != 0);
    }
    BY_CONTENT.iter().find(|b| b.0.as_bytes() == name).is_some_and(|(_, file)| path.join(file).is_file())
}

/// Copies inside these belong to programs; removing one breaks the program.
const MANAGED: [&str; 7] = ["node_modules", "site-packages", "venv", "steamapps", "drive_c", "games", "Games"];

/// Is the file somewhere duplicates may be offered from: in the home folder, not hidden, not a program's own?
pub fn offered(path: &Path, root: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(root) else { return false };
    inside(path, home()) && !rel.parent().into_iter().flat_map(Path::components).any(|c| {
        let c = c.as_os_str();
        c.as_bytes().starts_with(b".") || MANAGED.iter().any(|m| c == *m)
    })
}

#[derive(Clone, Debug)]
pub struct Big {
    pub size: u64,
    pub path: PathBuf,
    pub mtime: Time,
    pub key: (u64, u64),
    pub len: u64,
}

impl Big {
    /// Still the file that was scanned?
    pub fn unchanged(&self) -> bool {
        fsx::lstat(&self.path).is_ok_and(|s| s.is_file() && (s.mtime, s.key(), s.len) == (self.mtime, self.key, self.len))
    }
}

#[derive(Debug)]
pub struct Node {
    pub name: Box<[u8]>,
    pub parent: u32,
    /// Bytes below this folder, without the folder's own entry.
    pub size: u64,
    pub kids: Vec<u32>,
}

/// The finished scan. Folder 0 is the root.
#[derive(Debug, Default)]
pub struct Tree {
    pub root: PathBuf,
    pub dirs: Vec<Node>,
    pub big: Vec<Big>,
    /// (path, folder, when the project around it last changed; 0 if unknown)
    pub artifacts: Vec<(PathBuf, u32, i64)>,
    pub files: u64,
    /// Counts removals, so that views know when to refresh.
    pub edits: u64,
}

/// Progress of a running scan; set `stop` to abandon it.
#[derive(Default)]
pub struct Progress {
    pub stop: AtomicBool,
    pub files: AtomicU64,
}

struct Dir {
    id: u32,
    parent: u32,
    name: Box<[u8]>,
    size: u64,
}

struct Link {
    key: (u64, u64),
    dir: u32,
    name: Box<[u8]>,
    alloc: u64,
    len: u64,
    mtime: Time,
    file: bool,
}

#[derive(Default)]
struct Found {
    dirs: Vec<Dir>,
    big: Vec<Big>,
    links: Vec<Link>,
    artifacts: Vec<(PathBuf, u32, i64)>,
}

struct Walk<'a> {
    dev: u64,
    next: AtomicU32,
    progress: &'a Progress,
    /// One per worker thread, so the locks are never contended.
    found: Vec<Mutex<Found>>,
}

struct Job {
    id: u32,
    parent: u32,
    path: PathBuf,
    /// No hidden folder on the way here, so it is a project and not an installed app.
    plain: bool,
}

fn visit<'s>(w: &'s Walk, scope: &rayon::Scope<'s>, job: Job) {
    if w.progress.stop.load(Ordering::Relaxed) {
        return;
    }
    let (mut size, mut files, mut siblings, mut newest) = (0, 0, 0, 0);
    let mut subdirs: Vec<Box<[u8]>> = Vec::new();
    let mut big = Vec::new();
    let mut links = Vec::new();
    if let Ok(dir) = fsx::open_dir(&job.path) {
        let _ = fsx::list(&dir, |n| {
            let Ok(st) = fsx::stat_at(dir.as_raw_fd(), n) else { return };
            let name = n.to_bytes();
            if st.is_dir() {
                if st.dev == w.dev {
                    size += st.alloc;
                    subdirs.push(name.into());
                }
                return;
            }
            siblings |= proof(name);
            newest = newest.max(st.mtime.0);
            files += 1;
            if st.nlink > 1 {
                links.push(Link { key: st.key(), dir: job.id, name: name.into(), alloc: st.alloc, len: st.len,
                                  mtime: st.mtime, file: st.is_file() });
                return; // counted once, after the walk
            }
            size += st.alloc;
            if st.alloc >= MIB && st.is_file() {
                big.push(Big { size: st.alloc, path: job.path.join(OsStr::from_bytes(name)), mtime: st.mtime,
                               key: st.key(), len: st.len });
            }
        });
    }
    w.progress.files.fetch_add(files, Ordering::Relaxed);
    // ids are handed out by the parent, so a child's id is always higher than its parent's
    let first = w.next.fetch_add(subdirs.len() as u32, Ordering::Relaxed);
    let mut artifacts = Vec::new();
    for (id, name) in (first..).zip(subdirs) {
        let path = job.path.join(OsStr::from_bytes(&name));
        let junk = job.plain && inside(&path, home()) && artifact(&name, siblings, &path);
        if junk {
            artifacts.push((path.clone(), id, newest));
        }
        let next = Job { id, parent: job.id, path, plain: job.plain && !junk && !name.starts_with(b".") };
        scope.spawn(move |s| visit(w, s, next));
    }
    let name = job.path.file_name().map_or(&b""[..], |n| n.as_bytes()).into();
    let mut f = w.found[rayon::current_thread_index().unwrap_or(0) % w.found.len()].lock().unwrap();
    f.dirs.push(Dir { id: job.id, parent: job.parent, name, size });
    f.big.append(&mut big);
    f.links.append(&mut links);
    f.artifacts.append(&mut artifacts);
}

/// Walk `root` on all cores, staying on its filesystem. None if it was stopped.
pub fn scan(root: &Path, progress: &Progress) -> Option<Tree> {
    let mut tree = Tree { root: root.to_path_buf(), ..Tree::default() };
    let blank = |parent| Node { name: Box::default(), parent, size: 0, kids: vec![] };
    let Ok(top) = fsx::lstat(root) else {
        tree.dirs.push(blank(0));
        return Some(tree);
    };
    let w = Walk { dev: top.dev, next: AtomicU32::new(1), progress,
                   found: (0..rayon::current_num_threads().max(1)).map(|_| Mutex::default()).collect() };
    rayon::scope(|s| visit(&w, s, Job { id: 0, parent: 0, path: root.to_path_buf(), plain: true }));
    if progress.stop.load(Ordering::Relaxed) {
        return None;
    }
    let mut links = Vec::new();
    tree.dirs.resize_with(w.next.load(Ordering::Relaxed) as usize, || blank(0));
    for part in w.found {
        let mut part = part.into_inner().unwrap();
        for d in part.dirs {
            let node = &mut tree.dirs[d.id as usize];
            (node.name, node.parent, node.size) = (d.name, d.parent, d.size);
        }
        tree.big.append(&mut part.big);
        links.append(&mut part.links);
        tree.artifacts.append(&mut part.artifacts);
    }
    tree.count_links(links);
    for id in (1..tree.dirs.len()).rev() {
        let (parent, size) = (tree.dirs[id].parent as usize, tree.dirs[id].size);
        tree.dirs[parent].size += size;
        tree.dirs[parent].kids.push(id as u32);
    }
    tree.big.par_sort_unstable_by(|a, b| b.size.cmp(&a.size).then_with(|| a.path.cmp(&b.path)));
    tree.artifacts.par_sort_unstable();
    tree.files = progress.files.load(Ordering::Relaxed);
    Some(tree)
}

impl Tree {
    /// A file with several names counts once, under the same name whichever thread came first: one that may be
    /// offered as a duplicate if there is any, then the first in the alphabet.
    fn count_links(&mut self, mut links: Vec<Link>) {
        links.par_sort_unstable_by_key(|l| l.key);
        for same in links.chunk_by(|a, b| a.key == b.key) {
            let path = |l: &Link| self.path(l.dir).join(OsStr::from_bytes(&l.name));
            let (link, known) = if same.len() == 1 { (&same[0], None) } else {
                let (l, p) = same.iter().map(|l| (l, path(l)))
                    .min_by_key(|(_, p)| (!offered(p, &self.root), p.clone())).unwrap();
                (l, Some(p))
            };
            if link.alloc >= MIB && link.file {
                let path = known.unwrap_or_else(|| path(link));
                self.big.push(Big { size: link.alloc, path, mtime: link.mtime, key: link.key, len: link.len });
            }
            self.dirs[link.dir as usize].size += link.alloc;
        }
    }

    pub fn path(&self, mut id: u32) -> PathBuf {
        let mut parts = Vec::new();
        while id != 0 {
            parts.push(&self.dirs[id as usize].name);
            id = self.dirs[id as usize].parent;
        }
        let mut path = self.root.clone();
        path.extend(parts.iter().rev().map(|n| OsStr::from_bytes(n)));
        path
    }

    /// The scanned folder at `path`.
    pub fn find(&self, path: &Path) -> Option<u32> {
        let mut id = 0;
        for c in path.strip_prefix(&self.root).ok()?.components() {
            let want = c.as_os_str().as_bytes();
            id = *self.dirs[id as usize].kids.iter().find(|&&k| &*self.dirs[k as usize].name == want)?;
        }
        Some(id)
    }

    pub fn size(&self, path: &Path) -> Option<u64> {
        self.find(path).map(|id| self.dirs[id as usize].size)
    }

    /// Drop a removed path from the results without walking everything again.
    pub fn forget(&mut self, path: &Path, size: u64) {
        self.edits += 1;
        self.big.retain(|b| !b.path.starts_with(path));
        self.artifacts.retain(|a| !a.0.starts_with(path));
        let gone = self.find(path).filter(|&id| id != 0);
        let Some(mut at) = path.parent().and_then(|d| self.find(d)) else { return };
        if let Some(gone) = gone {
            self.dirs[at as usize].kids.retain(|&k| k != gone);
        }
        loop {
            let node = &mut self.dirs[at as usize];
            node.size = node.size.saturating_sub(size);
            if at == 0 {
                break;
            }
            at = node.parent;
        }
    }
}

/// A scan on its own thread.
pub struct Background {
    pub progress: Arc<Progress>,
    result: Arc<Mutex<Option<Tree>>>,
}

impl Background {
    pub fn start(root: PathBuf) -> Background {
        let (progress, result) = (Arc::new(Progress::default()), Arc::new(Mutex::new(None)));
        let (p, r) = (progress.clone(), result.clone());
        std::thread::spawn(move || {
            let tree = scan(&root, &p);
            *r.lock().unwrap() = tree;
        });
        Background { progress, result }
    }
    pub fn take(&self) -> Option<Tree> {
        self.result.lock().unwrap().take()
    }
}

impl Drop for Background {
    fn drop(&mut self) {
        self.progress.stop.store(true, Ordering::Relaxed);
    }
}
