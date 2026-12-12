//! The `*at` calls that open, link and remove names relative to a directory
//! already open, never following a symlink, so no path is resolved again
//! by name after it was checked (docs/guidelines/agents.md A11).

use std::ffi::{CStr, CString};
use std::fs::File;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

/// A file's device and inode: the same file, whatever its name now.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Id(libc::dev_t, libc::ino_t);

/// What one `fstat` says about an open file.
pub(super) struct Stat {
    pub(super) id: Id,
    pub(super) directory: bool,
    pub(super) regular: bool,
    /// The permission bits.
    pub(super) mode: u32,
    pub(super) mine: bool,
    pub(super) modified: i64,
}

/// `/`, the start of every walk.
pub(super) fn top() -> io::Result<File> {
    // SAFETY: a NUL-terminated literal, alive for the whole call.
    let fd = unsafe {
        libc::open(
            c"/".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    owned(fd)
}

/// A directory inside `dir`.
pub(super) fn directory(dir: &File, name: &CStr) -> io::Result<File> {
    open(dir, name, libc::O_RDONLY | libc::O_DIRECTORY, 0)
}

/// A file to read: a FIFO must not block the open, nor a terminal become
/// the process's own.
pub(super) fn read(dir: &File, name: &CStr) -> io::Result<File> {
    let flags = libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOCTTY;
    open(dir, name, flags, 0)
}

/// A new owner-only file; an existing name of any kind fails.
pub(super) fn create(dir: &File, name: &CStr) -> io::Result<File> {
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL;
    open(dir, name, flags, 0o600)
}

/// A new owner-only directory; an existing name of any kind fails.
pub(super) fn make_directory(dir: &File, name: &CStr) -> io::Result<()> {
    // SAFETY: an open descriptor and a NUL-terminated string, alive for the
    // whole call.
    check(unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o700) })
}

fn open(dir: &File, name: &CStr, flags: libc::c_int, mode: libc::c_uint) -> io::Result<File> {
    let flags = flags | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `dir` is an open descriptor and `name` a NUL-terminated
    // string, both alive for the whole call.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags, mode) };
    owned(fd)
}

fn owned(fd: libc::c_int) -> io::Result<File> {
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a non-negative `open`/`openat`/`dup` result is a new
    // descriptor that nothing else in this process holds.
    Ok(File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
}

/// A second name `to` in `into` for `from` in `dir`, failing if `to`
/// exists; across filesystems it fails with `EXDEV`.
pub(super) fn link(dir: &File, from: &CStr, into: &File, to: &CStr) -> io::Result<()> {
    // SAFETY: two open descriptors and two NUL-terminated strings, alive
    // for the whole call.
    check(unsafe {
        libc::linkat(
            dir.as_raw_fd(),
            from.as_ptr(),
            into.as_raw_fd(),
            to.as_ptr(),
            0,
        )
    })
}

pub(super) fn unlink(dir: &File, name: &CStr) -> io::Result<()> {
    // SAFETY: an open descriptor and a NUL-terminated string, alive for the
    // whole call.
    check(unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) })
}

pub(super) fn stat(file: &File) -> io::Result<Stat> {
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: an open descriptor and a buffer of `stat`'s size, which the
    // call fills when it succeeds.
    check(unsafe { libc::fstat(file.as_raw_fd(), stat.as_mut_ptr()) })?;
    // SAFETY: `fstat` succeeded, so `stat` is filled.
    Ok(described(unsafe { stat.assume_init() }))
}

/// What `name` in `dir` is, without following a symlink.
pub(super) fn stat_at(dir: &File, name: &CStr) -> io::Result<Stat> {
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    let (fd, flags) = (dir.as_raw_fd(), libc::AT_SYMLINK_NOFOLLOW);
    // SAFETY: an open descriptor, a NUL-terminated string and a buffer of
    // `stat`'s size, which the call fills when it succeeds.
    check(unsafe { libc::fstatat(fd, name.as_ptr(), stat.as_mut_ptr(), flags) })?;
    // SAFETY: `fstatat` succeeded, so `stat` is filled.
    Ok(described(unsafe { stat.assume_init() }))
}

fn described(stat: libc::stat) -> Stat {
    let kind = stat.st_mode & libc::S_IFMT;
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    let me = unsafe { libc::geteuid() };
    // `st_mode` is a u16 on macOS and already a u32 on Linux.
    #[allow(clippy::useless_conversion)]
    let mode = u32::from(stat.st_mode) & 0o7777;
    Stat {
        id: Id(stat.st_dev, stat.st_ino),
        directory: kind == libc::S_IFDIR,
        regular: kind == libc::S_IFREG,
        mode,
        mine: stat.st_uid == me,
        modified: stat.st_mtime,
    }
}

/// The names in `dir`, except `.` and `..`.
pub(super) fn names(dir: &File) -> io::Result<Vec<CString>> {
    // SAFETY: `dir` is an open descriptor; the copy is the stream's own.
    let copy = owned(unsafe { libc::dup(dir.as_raw_fd()) })?;
    // SAFETY: `copy` is an open directory descriptor, which the stream now
    // owns and `closedir` below closes.
    let stream = unsafe { libc::fdopendir(copy.as_raw_fd()) };
    if stream.is_null() {
        return Err(io::Error::last_os_error());
    }
    std::mem::forget(copy);
    let mut names = Vec::new();
    loop {
        // SAFETY: `stream` is the open stream from `fdopendir`.
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            break;
        }
        // SAFETY: `readdir` returned an entry whose name is NUL-terminated
        // and valid until the next call on this stream.
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        if name != c"." && name != c".." {
            names.push(name.to_owned());
        }
    }
    // SAFETY: `stream` is open and closed only here.
    unsafe { libc::closedir(stream) };
    Ok(names)
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
