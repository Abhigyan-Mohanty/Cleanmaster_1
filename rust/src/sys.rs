//! Small helpers around the process, the clock and other programs.
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub fn uid() -> u32 {
    unsafe { libc::getuid() }
}

pub fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

/// Local time as ("2026-12-24", "14:08:00").
pub fn local(secs: i64) -> (String, String) {
    unsafe {
        let mut t: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&secs, &mut t).is_null() {
            return ("?".into(), "?".into());
        }
        (format!("{:04}-{:02}-{:02}", t.tm_year as i64 + 1900, t.tm_mon + 1, t.tm_mday),
         format!("{:02}:{:02}:{:02}", t.tm_hour, t.tm_min, t.tm_sec))
    }
}

pub fn kernel() -> String {
    std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default().trim().to_string()
}

/// Bytes, as statvfs gives them.
pub struct Disk {
    pub total: u64,
    pub used: u64,
    /// Free for ordinary users.
    pub free: u64,
    /// Free, but only for root.
    pub held: u64,
}

pub fn disk(path: &Path) -> Disk {
    let Ok(p) = crate::fsx::cstr(path.as_os_str()) else { return Disk { total: 0, used: 0, free: 0, held: 0 } };
    unsafe {
        let mut s: libc::statvfs64 = std::mem::zeroed();
        if libc::statvfs64(p.as_ptr(), &mut s) != 0 {
            return Disk { total: 0, used: 0, free: 0, held: 0 };
        }
        let b = s.f_frsize;
        Disk { total: s.f_blocks * b, used: s.f_blocks.saturating_sub(s.f_bfree) * b, free: s.f_bavail * b,
               held: s.f_bfree.saturating_sub(s.f_bavail) * b }
    }
}

pub fn sync() {
    unsafe { libc::sync() }
}

pub fn which_in(name: &str, dirs: &str) -> bool {
    std::env::split_paths(dirs).any(|d| {
        let p = d.join(name);
        p.is_file() && crate::fsx::cstr(p.as_os_str()).is_ok_and(|c| unsafe { libc::access(c.as_ptr(), libc::X_OK) } == 0)
    })
}

pub fn which(name: &str) -> bool {
    which_in(name, &std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()))
}

/// What a read-only command prints; empty if it cannot run or takes over 30 seconds.
pub fn out(argv: &[&str]) -> String {
    let child = Command::new(argv[0]).args(&argv[1..]).env("LC_ALL", "C")
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn();
    let Ok(mut child) = child else { return String::new() };
    let mut pipe = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut text = Vec::new();
        let ok = pipe.read_to_end(&mut text).is_ok();
        let _ = tx.send(if ok { text } else { Vec::new() });
    });
    let end = Instant::now() + Duration::from_secs(30);
    let text = rx.recv_timeout(Duration::from_secs(30)).ok();
    loop {
        match child.try_wait() {
            Ok(None) if text.is_some() && Instant::now() < end => std::thread::sleep(Duration::from_millis(1)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return String::new();
            }
            _ => return text.map_or(String::new(), |t| String::from_utf8_lossy(&t).into_owned()),
        }
    }
}

pub fn home_from_env() -> PathBuf {
    if let Some(h) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        return h.into();
    }
    unsafe {
        let p = libc::getpwuid(libc::getuid());
        if p.is_null() {
            return PathBuf::new();
        }
        use std::os::unix::ffi::OsStrExt;
        std::ffi::OsStr::from_bytes(std::ffi::CStr::from_ptr((*p).pw_dir).to_bytes()).into()
    }
}

// ---------------------------------------------------------------- Ctrl-C while an action runs on the plain terminal

/// The user pressed Ctrl-C: stop before the next path.
pub struct Stopped;
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_int(_: libc::c_int) {
    INTERRUPTED.store(true, Ordering::SeqCst);
}

/// Without SA_RESTART, so that waiting for an answer ends too.
pub fn catch_interrupts() {
    INTERRUPTED.store(false, Ordering::SeqCst);
    unsafe {
        let mut a: libc::sigaction = std::mem::zeroed();
        a.sa_sigaction = on_int as extern "C" fn(libc::c_int) as usize;
        libc::sigaction(libc::SIGINT, &a, std::ptr::null_mut());
    }
}

pub fn interrupted() -> bool {
    INTERRUPTED.load(Ordering::SeqCst)
}

pub fn check() -> Result<(), Stopped> {
    if interrupted() { Err(Stopped) } else { Ok(()) }
}

/// One line from the terminal; None at end of input.
pub fn read_line() -> Result<Option<String>, Stopped> {
    let mut line = Vec::new();
    loop {
        check()?;
        let mut b = 0u8;
        match unsafe { libc::read(0, &mut b as *mut u8 as *mut libc::c_void, 1) } {
            1 if b == b'\n' => return Ok(Some(String::from_utf8_lossy(&line).into_owned())),
            1 => line.push(b),
            0 => return Ok(None),
            _ if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => {}
            _ => return Ok(None),
        }
    }
}
