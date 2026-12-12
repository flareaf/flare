//! Serialize SQLite and the in-memory MLS snapshot across hosts (docs/app-push.md
//! "One writer"; docs/guidelines/delivery.md D2 and app.md F3).

use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::MutexGuard;
use tokio::time::{Instant, sleep_until, timeout_at};

use super::{Core, Listener, Loaded, Settings};
use crate::lock::{LockFile, TryAcquire, WriterLock};
use crate::net::CellAddr;
use crate::secrets::SecretStore;
use crate::session::{Failure, Session};

#[cfg(unix)]
mod relocate;

const RETRY: Duration = Duration::from_millis(50);

/// Holds a CLI profile from before command setup, including agent pairing
/// before there is a database. Hand it to Core; never reopen its lock file.
#[must_use]
pub struct ExclusiveWriter {
    dir: PathBuf,
    writer: WriterLock,
}

#[derive(Debug)]
pub enum ExclusiveError {
    Busy,
    Io,
}

impl ExclusiveWriter {
    pub async fn acquire(dir: &Path) -> Result<Self, ExclusiveError> {
        let writer = try_writer(dir).await?;
        Ok(Self {
            dir: dir.to_path_buf(),
            writer,
        })
    }

    pub fn into_core(
        self,
        cell: CellAddr,
        server: String,
        secrets: Arc<dyn SecretStore>,
        listener: Listener,
    ) -> Core {
        let settings = Settings {
            data_dir: self.dir,
            cell,
            server,
        };
        Core::new_with_writer(settings, secrets, listener, Some(self.writer), false)
    }
}

async fn try_writer(dir: &Path) -> Result<WriterLock, ExclusiveError> {
    LockFile::open(dir)
        .await
        .map_err(|()| ExclusiveError::Io)?
        .try_acquire()
        .map_err(|e| match e {
            TryAcquire::Busy(_) => ExclusiveError::Busy,
            TryAcquire::Io => ExclusiveError::Io,
        })
}

pub(crate) enum LoadDeadline {
    /// The OS lock was contended until the deadline.
    Busy,
    /// The caller had no time left, or the slot/open/keychain work ran out of time.
    Elapsed,
}

pub(crate) struct Held<'a> {
    // Enrollment may install after observing None, without dropping this
    // lease between checking the vault and opening the new store.
    empty: Option<WriterLock>,
    slot: MutexGuard<'a, Option<Session>>,
}

impl<'a> Held<'a> {
    pub(crate) fn guard(&self) -> &MutexGuard<'a, Option<Session>> {
        &self.slot
    }

    /// Clone the already-held lock, e.g. to keep it after closing SQLCipher.
    pub(crate) fn writer(&self) -> Result<WriterLock, Failure> {
        self.slot
            .as_ref()
            .map(|session| session.store.writer())
            .or_else(|| self.empty.clone())
            .ok_or(Failure::State)
    }
}

impl Deref for Held<'_> {
    type Target = Option<Session>;

    fn deref(&self) -> &Self::Target {
        &self.slot
    }
}

impl DerefMut for Held<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.slot
    }
}

impl Core {
    /// An immediate OS-lock attempt for UI and calls already inside a turn.
    pub(crate) async fn session(&self) -> (Held<'_>, Loaded) {
        let (held, loaded) = self.session_try().await;
        (held, loaded.unwrap_or(Loaded::Unavailable))
    }

    /// As `session`, but `None` when another process holds the OS lock.
    pub(crate) async fn session_try(&self) -> (Held<'_>, Option<Loaded>) {
        self.session_attempt(&mut None, None).await
    }

    /// Wait only when called outside other turns. `until` is the caller's
    /// absolute deadline, not a fresh budget for subsequently reading the mailbox.
    pub(crate) async fn session_until(
        &self,
        until: Instant,
    ) -> Result<(Held<'_>, Loaded), LoadDeadline> {
        let mut file = None;
        loop {
            if Instant::now() >= until {
                return Err(LoadDeadline::Elapsed);
            }
            let (held, loaded) = timeout_at(until, self.session_attempt(&mut file, Some(until)))
                .await
                .map_err(|_| LoadDeadline::Elapsed)?;
            if let Some(loaded) = loaded {
                if Instant::now() >= until {
                    return Err(LoadDeadline::Elapsed);
                }
                return Ok((held, loaded));
            }
            drop(held);
            sleep_until((Instant::now() + RETRY).min(until)).await;
            if Instant::now() >= until {
                return Err(LoadDeadline::Busy);
            }
        }
    }

    /// For an install or wipe that intentionally must not run normal load.
    /// Try once, so calling this inside a local turn cannot wait on a holder.
    pub(crate) async fn try_writer(&self) -> Result<WriterLock, ExclusiveError> {
        match &self.inner.exclusive_writer {
            Some(writer) => Ok(writer.clone()),
            None => try_writer(&self.inner.settings.data_dir).await,
        }
    }

    // A None outcome means actual lock contention; file is returned for
    // the retry. The slot is never held over an OS-lock wait or blocking open.
    async fn session_attempt(
        &self,
        file: &mut Option<LockFile>,
        until: Option<Instant>,
    ) -> (Held<'_>, Option<Loaded>) {
        let lifecycle = &self.inner.lifecycle;
        let mut held = Held {
            slot: self.inner.session.lock().await,
            empty: None,
        };
        if *lifecycle.borrow() {
            return (held, Some(Loaded::Unavailable));
        }
        if held.is_some() {
            return (held, Some(Loaded::Ready));
        }
        let writer = if let Some(writer) = &self.inner.exclusive_writer {
            writer.clone()
        } else {
            if file.is_none() {
                drop(held);
                let opened = LockFile::open(&self.inner.settings.data_dir).await;
                held = Held {
                    slot: self.inner.session.lock().await,
                    empty: None,
                };
                if *lifecycle.borrow() {
                    return (held, Some(Loaded::Unavailable));
                }
                if held.is_some() {
                    return (held, Some(Loaded::Ready));
                }
                *file = opened.ok();
            }
            match file.take().map(LockFile::try_acquire) {
                Some(Ok(writer)) => writer,
                Some(Err(TryAcquire::Busy(opened))) => {
                    *file = Some(opened);
                    return (held, None);
                }
                _ => return (held, Some(Loaded::Unavailable)),
            }
        };
        if until.is_some_and(|until| Instant::now() >= until) {
            return (held, Some(Loaded::Unavailable));
        }
        let loaded = self.load(&mut held, &writer, until).await;
        // A synchronous SQLCipher open cannot be preempted. Close a newly
        // loaded store if opening it used what remained of the budget.
        if until.is_some_and(|until| Instant::now() >= until) {
            *held = None;
            return (held, Some(Loaded::Unavailable));
        }
        if matches!(loaded, Loaded::None) || self.inner.erasure.pending() {
            held.empty = Some(writer);
        }
        (held, Some(loaded))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::Arc;

    use super::{Core, Duration, ExclusiveWriter, Instant, LoadDeadline, Path, Settings};
    use crate::net::CellAddr;
    use crate::outcome::{AccountState, CreateKeys};
    use crate::secrets::MemorySecrets;

    fn settings(dir: &Path) -> Settings {
        Settings {
            data_dir: dir.into(),
            cell: CellAddr::https("example.test"),
            server: "example.test".into(),
        }
    }

    #[tokio::test]
    async fn writer_lock_excludes_a_different_core_even_with_no_account() {
        let dir = tempfile::tempdir().unwrap();
        let first = ExclusiveWriter::acquire(dir.path()).await.unwrap();
        let secrets = Arc::new(MemorySecrets::default());
        let second = Core::new(settings(dir.path()), secrets, Box::new(|_| {}));
        assert!(matches!(
            second.session_until(Instant::now()).await,
            Err(LoadDeadline::Elapsed)
        ));
        assert!(matches!(
            second
                .session_until(Instant::now() + Duration::from_millis(150))
                .await,
            Err(LoadDeadline::Busy)
        ));
        assert!(matches!(
            second.create_keys("Ana").await,
            CreateKeys::Failed
        ));
        assert!(!second.db_path().exists());
        drop(first);
        assert!(matches!(
            second.create_keys("Ana").await,
            CreateKeys::Created
        ));
    }

    #[tokio::test]
    async fn writer_lock_reopens_the_store_after_the_session_closes() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = Arc::new(MemorySecrets::default());
        let first = Core::new(settings(dir.path()), secrets.clone(), Box::new(|_| {}));
        assert!(matches!(
            first.create_keys("Ana").await,
            CreateKeys::Created
        ));
        let second = Core::new(settings(dir.path()), secrets, Box::new(|_| {}));
        assert!(matches!(second.account().await, AccountState::Unavailable));
        drop(first);
        assert!(
            matches!(second.account().await, AccountState::Unpublished { name, .. } if name == "Ana")
        );
    }

    #[tokio::test]
    async fn writer_lock_reload_uses_saved_route_unless_the_host_has_an_override() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = Arc::new(MemorySecrets::default());
        let mut initial = settings(dir.path());
        initial.cell.base = "http://127.0.0.1:4100".into();
        let first = Core::new(initial.clone(), secrets.clone(), Box::new(|_| {}));
        assert_eq!(first.create_keys("Ana").await, CreateKeys::Created);
        drop(first);

        let headless = Settings {
            cell: CellAddr {
                host: String::new(),
                base: String::new(),
            },
            ..initial.clone()
        };
        let reopened = Core::new(headless, secrets.clone(), Box::new(|_| {}));
        let address = reopened
            .with_session(|session| Ok(session.net.client.cell().clone()))
            .await
            .unwrap();
        assert_eq!(address, initial.cell);
        drop(reopened);

        initial.cell.base = "http://127.0.0.1:4200".into();
        let overridden = Core::new(initial.clone(), secrets, Box::new(|_| {}));
        let address = overridden
            .with_session(|session| Ok(session.net.client.cell().clone()))
            .await
            .unwrap();
        assert_eq!(address, initial.cell);
    }
}
