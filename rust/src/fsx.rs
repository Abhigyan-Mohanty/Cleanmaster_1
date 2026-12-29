//! Thin wrappers over the Linux calls the rest needs. All directory access is by file descriptor and never
//! follows a symlink in the last component; `unsafe` lives here (and in two small libc helpers in `sys`).
use std::cell::Cell;
use std::ffi::{CStr, CString, OsStr};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

pub type Time = (i64, i64);

#[derive(Clone, Copy, Debug)]
pub struct Stat {
    pub dev: u64,
    pub ino: u64,
    pub mode: u32,
    pub nlink: u64,
    pub uid: u32,
    /// Allocated bytes.
    pub alloc: u64,
    /// Apparent size.
    pub len: u64,
    pub mtime: Time,
    pub ctime: Time,
}

impl Stat {
    fn from(s: &libc::stat64) -> Stat {
        Stat {
            dev: s.st_dev,
            ino: s.st_ino,
            mode: s.st_mode,
            nlink: s.st_nlink as u64,
            uid: s.st_uid,
            alloc: s.st_blocks as u64 * 512,
            len: s.st_size as u64,
            mtime: (s.st_mtime, s.st_mtime_nsec),
            ctime: (s.st_ctime, s.st_ctime_nsec),
        }
    }
    fn is(&self, kind: u32) -> bool {
        self.mode & libc::S_IFMT == kind
    }
    pub fn is_dir(&self) -> bool {
        self.is(libc::S_IFDIR)
    }
    pub fn is_file(&self) -> bool {
        self.is(libc::S_IFREG)
    }
    pub fn is_link(&self) -> bool {
        self.is(libc::S_IFLNK)
    }
    pub fn is_live(&self) -> bool {
        self.is(libc::S_IFSOCK) || self.is(libc::S_IFIFO)
    }
    pub fn key(&self) -> (u64, u64) {
        (self.dev, self.ino)
    }
}

pub fn cstr(s: &OsStr) -> io::Result<CString> {
    CString::new(s.as_bytes()).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))
}

fn check(r: libc::c_int) -> io::Result<()> {
    if r == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// lstat relative to a directory.
pub fn stat_at(dir: RawFd, name: &CStr) -> io::Result<Stat> {
    unsafe {
        let mut s: libc::stat64 = std::mem::zeroed();
        check(libc::fstatat64(dir, name.as_ptr(), &mut s, libc::AT_SYMLINK_NOFOLLOW))?;
        Ok(Stat::from(&s))
    }
}

pub fn lstat(path: &Path) -> io::Result<Stat> {
    stat_at(libc::AT_FDCWD, &*cstr(path.as_os_str())?)
}

pub fn fstat(fd: &impl AsRawFd) -> io::Result<Stat> {
    unsafe {
        let mut s: libc::stat64 = std::mem::zeroed();
        check(libc::fstat64(fd.as_raw_fd(), &mut s))?;
        Ok(Stat::from(&s))
    }
}

/// Open a directory for listing; a symlink in the last component is an error, not followed.
pub fn open_dir(path: &Path) -> io::Result<OwnedFd> {
    let p = cstr(path.as_os_str())?;
    own(unsafe { libc::open(p.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) })
}

fn own(fd: libc::c_int) -> io::Result<OwnedFd> {
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

fn openat2(dir: RawFd, name: &CStr, flags: libc::c_int, resolve: u64) -> io::Result<OwnedFd> {
    unsafe {
        let mut how: libc::open_how = std::mem::zeroed();
        how.flags = (flags | libc::O_CLOEXEC) as u64;
        how.resolve = resolve;
        own(libc::syscall(libc::SYS_openat2, dir, name.as_ptr(), &how, std::mem::size_of_val(&how)) as libc::c_int)
    }
}

/// Open an absolute, canonical folder. Fails if any component has become a symlink meanwhile.
pub fn open_canonical(path: &Path) -> io::Result<OwnedFd> {
    openat2(libc::AT_FDCWD, &*cstr(path.as_os_str())?, libc::O_PATH | libc::O_DIRECTORY, libc::RESOLVE_NO_SYMLINKS)
}

/// Open a subfolder for listing. Fails with ELOOP on a symlink and EXDEV on any mount point, bind mounts included.
pub fn open_child(dir: &OwnedFd, name: &CStr) -> io::Result<OwnedFd> {
    openat2(
        dir.as_raw_fd(),
        name,
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
        libc::RESOLVE_NO_SYMLINKS | libc::RESOLVE_NO_XDEV | libc::RESOLVE_BENEATH,
    )
}

pub fn unlink_at(dir: &OwnedFd, name: &CStr, folder: bool) -> io::Result<()> {
    check(unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), if folder { libc::AT_REMOVEDIR } else { 0 }) })
}

/// Open a regular file for reading without following a symlink or hanging on a FIFO that took its place.
pub fn open_file(path: &Path) -> io::Result<std::fs::File> {
    let p = cstr(path.as_os_str())?;
    let fd = own(unsafe { libc::open(p.as_ptr(), libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC) })?;
    if !fstat(&fd)?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    Ok(fd.into())
}

pub fn drop_pages(f: &std::fs::File) {
    unsafe { libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
}

const BUF: usize = 64 << 10;
thread_local!(static BUFFER: Cell<Vec<u64>> = const { Cell::new(Vec::new()) });

/// Call `f(name)` for every entry except . and .. ; a read error ends the listing with that error.
pub fn list(dir: &OwnedFd, mut f: impl FnMut(&CStr)) -> io::Result<()> {
    let mut buf = BUFFER.take(); // taken, not borrowed, so a nested call just makes its own
    buf.resize(BUF / 8, 0);
    let result = loop {
        let n = unsafe { libc::syscall(libc::SYS_getdents64, dir.as_raw_fd(), buf.as_mut_ptr(), BUF) };
        if n <= 0 {
            break if n == 0 { Ok(()) } else { Err(io::Error::last_os_error()) };
        }
        let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, n as usize) };
        let mut at = 0;
        while at < bytes.len() {
            // struct linux_dirent64: ino u64, off u64, reclen u16, type u8, name[]
            let len = u16::from_ne_bytes([bytes[at + 16], bytes[at + 17]]) as usize;
            if let Ok(name) = CStr::from_bytes_until_nul(&bytes[at + 19..at + len]) {
                if name != c"." && name != c".." {
                    f(name);
                }
            }
            at += len;
        }
    };
    BUFFER.set(buf);
    result
}
