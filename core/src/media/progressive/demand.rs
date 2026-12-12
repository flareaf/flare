//! Raising and lowering a Play attempt's demand for its row
//! (docs/guidelines/app.md F6, F8; delivery.md D13). Both run under the
//! session lock and decide on the attempt registry there, so an End that
//! closed the attempt first leaves no demand behind, and a demand another
//! open attempt still holds is never lowered. The worker is woken either
//! way: a lowered demand ends a playback-only transfer.

use super::FileKey;
use crate::clock::unix_millis;
use crate::engine::Core;
use crate::media::download::cache_event;
use crate::store::attachments::demand::{self, Copy};

impl FileKey {
    pub(super) fn copy(&self) -> Copy<'_> {
        Copy {
            chat_id: &self.chat_id,
            message_id: &self.message_id,
            index: self.index,
            digest: &self.digest,
        }
    }
}

impl Core {
    /// Demand `key` for the open attempt `seq`: false when the attempt
    /// closed or the row is no longer one a Play can fetch.
    pub(super) async fn raise_demand(&self, seq: u64, key: &FileKey) -> bool {
        let leases = &self.inner.playback;
        let raised = self
            .with_session(|session| {
                if !leases.is_open(seq) {
                    return Ok(false);
                }
                let me = session.identity;
                let event = session.store.tx(|tx| {
                    Ok(match demand::raise(tx, &key.copy(), unix_millis())? {
                        Some(true) => Some(Some(cache_event(
                            tx,
                            key.chat_id.clone(),
                            &key.message_id,
                            &me,
                        )?)),
                        Some(false) => Some(None),
                        None => None,
                    })
                })?;
                let Some(event) = event else {
                    return Ok(false);
                };
                leases.set_demand(seq);
                // Told before the lock goes, in commit order.
                if let Some(event) = event {
                    self.emit(event);
                }
                Ok(true)
            })
            .await
            .unwrap_or(false);
        if raised {
            self.wake_cache();
        }
        raised
    }

    /// Lower a demand an attempt gave back, unless another open attempt
    /// of the same row holds it.
    pub(super) async fn lower_demand(&self, key: Option<FileKey>) {
        let Some(key) = key else {
            return;
        };
        let leases = &self.inner.playback;
        let lowered = self
            .with_session(|session| {
                if leases.holds_demand(&key) {
                    return Ok(false);
                }
                let me = session.identity;
                let event = session.store.tx(|tx| {
                    if !demand::lower(tx, &key.copy(), unix_millis())? {
                        return Ok(None);
                    }
                    cache_event(tx, key.chat_id.clone(), &key.message_id, &me).map(Some)
                })?;
                if let Some(event) = event {
                    self.emit(event);
                }
                Ok(true)
            })
            .await
            .unwrap_or(false);
        if lowered {
            self.wake_cache();
        }
    }

    pub(super) fn wake_cache(&self) {
        self.inner.cache_settled.notify_waiters();
        self.inner.cache_wake.notify_one();
    }
}
