//! Deadline-bounded mailbox catch-up without a running app (docs/app-push.md
//! "What every phone does"; docs/guidelines/delivery.md D2, D18 and envelopes.md E3).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::{Instant, sleep_until};
use zeroize::Zeroizing;

use super::take::{Delivery, Step};
use crate::engine::{Core, LoadDeadline, Loaded, Settings};
use crate::net::{CellAddr, NetError};
use crate::notify::{Drained, Notification, NotificationKind};
use crate::secrets::{SecretError, SecretStore};
use crate::session::Failure;
use crate::store::notify::unread_total;
use crate::vault::ITEM;

// A suspended phone may have a whole mailbox waiting. Keep only the newest
// previews for its notification drawer, but store and acknowledge every item.
const MAX_NOTIFICATIONS: usize = 64;

impl Core {
    /// Drain on a separate writer. If the foreground session is still open,
    /// this waits for it to close rather than borrowing its MLS snapshot.
    pub async fn drain_once(&self, within: Duration) -> Drained {
        drain(within, || {
            let core = Core::new(
                self.inner.settings.clone(),
                Arc::clone(&self.inner.secrets),
                Box::new(|_| {}),
            );
            #[cfg(any(test, feature = "test-clock"))]
            let core = {
                let mut core = core;
                self.inherit_call_clock(&mut core);
                core
            };
            core
        })
        .await
    }

    async fn drain_until(&self, until: Instant) -> Drained {
        // This Core belongs to this drain alone. Its session retains the writer
        // across mailbox I/O until the stream closes and Core is dropped.
        let (session, loaded) = match self.session_until(until).await {
            Ok(loaded) => loaded,
            Err(LoadDeadline::Busy) => return Drained::Busy,
            Err(LoadDeadline::Elapsed) => return incomplete(),
        };
        match loaded {
            Loaded::Ready if session.as_ref().is_some_and(|s| s.net.registered()) => (),
            Loaded::Ready | Loaded::None => return Drained::NoAccount,
            Loaded::Locked => return Drained::Locked,
            Loaded::Unavailable => return Drained::Failed,
        }
        drop(session);

        let mut notifications = Vec::new();
        let complete = tokio::select! {
            biased;
            () = sleep_until(until) => false,
            result = self.read_finite(until, &mut notifications) => match result {
                Ok(complete) => complete,
                // An item can commit and render before its ack fails. Do not
                // lose the preview when the persisted cursor has advanced.
                Err(_) if Instant::now() >= until || !notifications.is_empty() => false,
                Err(_) => return Drained::Failed,
            },
        };
        let now = self.call_now();
        notifications.retain(|entry| {
            !matches!(entry.kind, NotificationKind::Call { expires_at: Some(at), .. } if now >= at)
        });
        keep_latest(&mut notifications);

        // Read the badge from the same store, including any committed item
        // whose ack was cancelled. There is no other task using this slot.
        let session = self.inner.session.lock().await;
        let Some(session) = session.as_ref() else {
            return Drained::Failed;
        };
        let Ok(unread) = unread_total(session.store.conn()) else {
            return Drained::Failed;
        };
        Drained::Ok {
            notifications,
            unread,
            complete,
        }
    }

    async fn read_finite(
        &self,
        until: Instant,
        notifications: &mut Vec<Notification>,
    ) -> Result<bool, Failure> {
        let (net, mut stream, mut cursor) = self.mailbox(false).await?;
        while Instant::now() < until {
            let line = match stream.next().await {
                Ok(Some(line)) => line,
                // Clean EOF or a broken body is not the cell's `end` line.
                Ok(None) | Err(NetError::Unreachable) => return Ok(false),
                Err(error) => return Err(error.into()),
            };
            if Instant::now() >= until {
                break;
            }
            let step = self
                .take_line(
                    &net,
                    &mut cursor,
                    line,
                    &mut Delivery::Collect(notifications),
                )
                .await?;
            // Compact in batches instead of shifting the whole preview list
            // for every item on a long backlog.
            if notifications.len() > 2 * MAX_NOTIFICATIONS {
                keep_latest(notifications);
            }
            if let Step::End { complete } = step {
                return Ok(complete);
            }
        }
        Ok(false)
    }
}

/// Drain using a vault retrieved by a native host without the app runtime.
/// Take ownership of the bytes even if the returned future is never polled.
pub fn drain_headless(
    data_dir: PathBuf,
    vault: Vec<u8>,
    within: Duration,
) -> impl Future<Output = Drained> + Send {
    let secrets = DrainSecrets(Zeroizing::new(vault));
    drain(within, move || {
        // The enrolled account supplies its own cell, including the persisted
        // development address when it has one. Headless never enrolls.
        let settings = Settings {
            data_dir,
            cell: CellAddr {
                host: String::new(),
                base: String::new(),
            },
            server: String::new(),
        };
        Core::new_headless(settings, Arc::new(secrets))
    })
}

async fn drain(within: Duration, isolated: impl FnOnce() -> Core) -> Drained {
    if within.is_zero() {
        return incomplete();
    }
    let Some(until) = Instant::now().checked_add(within) else {
        return Drained::Failed;
    };
    isolated().drain_until(until).await
}

fn incomplete() -> Drained {
    Drained::Ok {
        notifications: Vec::new(),
        unread: 0,
        complete: false,
    }
}

fn keep_latest(notifications: &mut Vec<Notification>) {
    let excess = notifications.len().saturating_sub(MAX_NOTIFICATIONS);
    if excess != 0 {
        drop(notifications.drain(..excess));
    }
}

struct DrainSecrets(Zeroizing<Vec<u8>>);

impl SecretStore for DrainSecrets {
    fn get(&self, name: &str) -> Result<Option<Vec<u8>>, SecretError> {
        Ok((name == ITEM).then(|| self.0.to_vec()))
    }

    fn put(&self, _: &str, _: &[u8]) -> Result<(), SecretError> {
        Err(SecretError::Unavailable)
    }

    fn delete(&self, _: &str) -> Result<(), SecretError> {
        Err(SecretError::Unavailable)
    }
}
