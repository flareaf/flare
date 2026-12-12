//! One writer over the encrypted store (docs/app-push.md "One writer";
//! docs/guidelines/envelopes.md E2 and delivery.md D2).

use std::fs::{DirBuilder, File, OpenOptions, TryLockError};
use std::path::Path;
use std::sync::Arc;

pub(crate) const FILE_NAME: &str = "flare.lock";

/// The database and an enclosing erase may share this *already locked*
/// descriptor. Separate cores open separate descriptors on the same inode.
#[derive(Clone)]
pub(crate) struct WriterLock {
    _file: Option<Arc<LockedFile>>,
}

struct LockedFile(File);

impl Drop for LockedFile {
    fn drop(&mut self) {
        // A concurrent spawn can briefly inherit the file description.
        // Release the last Rust owner's lock even if that copy stays open.
        #[cfg(not(target_os = "android"))]
        let _ = self.0.unlock();
        #[cfg(target_os = "android")]
        let _ = android_flock(&self.0, libc::LOCK_UN);
    }
}

pub(crate) struct LockFile(File);

pub(crate) enum TryAcquire {
    Busy(LockFile),
    Io,
}

impl WriterLock {
    #[cfg(test)]
    pub(crate) fn for_store_test() -> Self {
        Self { _file: None }
    }
}

impl LockFile {
    pub(crate) async fn open(dir: &Path) -> Result<Self, ()> {
        let dir = dir.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let mut mkdir = DirBuilder::new();
            mkdir.recursive(true);
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut mkdir, 0o700);
            mkdir.create(&dir).map_err(|_| ())?;
            let mut file = OpenOptions::new();
            file.create(true).truncate(false).read(true).write(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut file, 0o600);
            // Erase leaves this inode and its directory in place. Unlinking
            // it lets a waiter and a new opener lock different inodes.
            file.open(dir.join(FILE_NAME)).map(Self).map_err(|_| ())
        })
        .await
        .map_err(|_| ())?
    }

    pub(crate) fn try_acquire(self) -> Result<WriterLock, TryAcquire> {
        #[cfg(not(target_os = "android"))]
        let attempt = self.0.try_lock();
        #[cfg(target_os = "android")]
        let attempt = android_flock(&self.0, libc::LOCK_EX | libc::LOCK_NB).map_err(|error| {
            if error.kind() == std::io::ErrorKind::WouldBlock {
                TryLockError::WouldBlock
            } else {
                TryLockError::Error(error)
            }
        });
        match attempt {
            Ok(()) => Ok(WriterLock {
                _file: Some(Arc::new(LockedFile(self.0))),
            }),
            Err(TryLockError::WouldBlock) => Err(TryAcquire::Busy(self)),
            Err(TryLockError::Error(_)) => Err(TryAcquire::Io),
        }
    }
}

// The pinned toolchain returns Unsupported on Android, even though Bionic
// provides flock. Both the app and headless Rust use this same description lock.
#[cfg(target_os = "android")]
fn android_flock(file: &File, operation: libc::c_int) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;

    // SAFETY: `file` keeps the borrowed descriptor alive for the call.
    if unsafe { libc::flock(file.as_raw_fd(), operation) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn last_writer_releases_even_an_inherited_descriptor() {
        let dir = tempfile::tempdir().unwrap();
        let file = LockFile::open(dir.path()).await.unwrap();
        let inherited = file.0.try_clone().unwrap();
        let Ok(writer) = file.try_acquire() else {
            panic!("initial writer");
        };
        let last = writer.clone();
        drop(writer);
        assert!(matches!(
            LockFile::open(dir.path()).await.unwrap().try_acquire(),
            Err(TryAcquire::Busy(_))
        ));
        drop(last);
        assert!(
            LockFile::open(dir.path())
                .await
                .unwrap()
                .try_acquire()
                .is_ok()
        );
        drop(inherited);
    }
}
