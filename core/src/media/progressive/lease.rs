//! A lease's length and bounded local reads (docs/guidelines/app.md F8;
//! envelopes.md E2, E3, E12): a range is checked before it takes a slot
//! or touches the transfer; a read waits only for the sequential verified
//! prefix, holds no session lock while it waits, returns at once when the
//! lease is revoked or what authorizes it changes, checks its bytes again,
//! and returns them only if the lease, row, cutoff, owner, group
//! membership and transfer all still hold after the I/O. A reread that
//! finds the copy changed fails that copy for the transfer's owner too.

use tokio::time::Instant;

use super::{End, MAX_SPAN, READ_WAIT, RECHECK, View, reader};
use crate::blob::BlobError;
use crate::engine::Core;
use crate::outcome::PlaybackRead;

impl Core {
    /// The file's whole length for a live, authorized lease: from its
    /// authenticated pointer, with no read of the network or the file.
    pub async fn playback_len(&self, playback_id: &str) -> Option<u64> {
        let view = self.live(playback_id).await?;
        self.authorized(&view).await.then_some(view.plain_len)
    }

    /// File bytes `start..=end` of a live lease, once the verified prefix
    /// covers them: busy after three seconds or with two reads already
    /// running, nothing at all for a range outside the file or wider than
    /// 1 MiB, or once the lease or what authorizes it changed.
    pub async fn read_playback(&self, playback_id: &str, start: u64, end: u64) -> PlaybackRead {
        let leases = &self.inner.playback;
        let Some(view) = self.live(playback_id).await else {
            return PlaybackRead::Gone;
        };
        if start > end || end >= view.plain_len || end - start >= MAX_SPAN {
            return PlaybackRead::Gone;
        }
        let Some(_slot) = view.slot() else {
            return PlaybackRead::Busy;
        };
        let Some(needed) = reader::needed(&view.commitments, end) else {
            return PlaybackRead::Gone;
        };
        if !self.authorized(&view).await {
            self.retire(&view).await;
            return PlaybackRead::Gone;
        }
        let mut coverage = view.transfer.coverage.subscribe();
        let mut revoked = view.revoked.subscribe();
        let deadline = Instant::now() + READ_WAIT;
        let mut recheck = tokio::time::interval_at(Instant::now() + RECHECK, RECHECK);
        let ready = loop {
            tokio::select! {
                // Each wait gives back an owned value: no watch guard
                // outlives its arm, so the read stays Send.
                held = async {
                    coverage
                        .wait_for(|held| held.verified >= needed || held.end != End::Running)
                        .await
                        .map(|held| (held.verified >= needed, held.end))
                } => break held,
                // Ended or replaced while waiting: no bytes, and no busy wait.
                _ = async { revoked.wait_for(|revoked| *revoked).await.is_ok() } => {
                    return PlaybackRead::Gone;
                }
                () = tokio::time::sleep_until(deadline) => return PlaybackRead::Busy,
                _ = recheck.tick() => {
                    // The session, membership or row changed while waiting.
                    if !self.authorized(&view).await {
                        self.retire(&view).await;
                        return PlaybackRead::Gone;
                    }
                }
            }
        };
        match ready {
            Ok((true, End::Running | End::Complete)) => (),
            _ => {
                self.retire(&view).await;
                return PlaybackRead::Gone;
            }
        }
        let read = view.clone();
        let bytes = tokio::task::spawn_blocking(move || {
            let part = crate::media::download::files::part_path(&read.path);
            let source = reader::Source {
                key: &read.key,
                commitments: &read.commitments,
                plain_len: read.plain_len,
                part: &part,
                sealed: &read.path,
            };
            reader::read(&source, start, end)
        })
        .await;
        let mut bytes = match bytes {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(BlobError::Tampered)) => {
                // The copy changed after it was verified: no Play, save,
                // cache or count may use it.
                view.transfer.tampered();
                let demand = leases.retire(&view);
                self.fail_tampered(&view.file, &view.transfer_id).await;
                self.lower_demand(demand).await;
                return PlaybackRead::Gone;
            }
            _ => {
                self.retire(&view).await;
                return PlaybackRead::Gone;
            }
        };
        // After the I/O, last of all: the same lease, row, cutoff, owner
        // and membership, and a copy still serving, or no byte.
        if !self.authorized(&view).await {
            zeroize::Zeroize::zeroize(&mut bytes);
            return PlaybackRead::Gone;
        }
        PlaybackRead::Bytes(bytes)
    }

    /// The live lease `id`; an idle one is retired as it is found.
    async fn live(&self, playback_id: &str) -> Option<View> {
        match self.inner.playback.view(playback_id) {
            Ok(view) => Some(view),
            Err(demand) => {
                self.lower_demand(demand).await;
                None
            }
        }
    }

    async fn retire(&self, view: &View) {
        let demand = self.inner.playback.retire(view);
        self.lower_demand(demand).await;
    }
}
