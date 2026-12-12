//! Play and End (docs/guidelines/app.md F8; envelopes.md E2, E3, E12): a
//! Play opens a named attempt before native waits on anything, demands its
//! row for itself, and gets a lease only if, at the moment it is minted,
//! the attempt is still current, on the same session, and its writer
//! transfer still serves. End closes a lease or a pending attempt and
//! lowers the demand before it answers.

use std::sync::Arc;

use tokio::sync::watch;
use tokio::time::Instant;

use super::attempt::{self, Opening};
use super::authorize::Admit;
use super::job::{Asked, Writer};
use super::{BEGIN_WAIT, End, FileKey, Lease, POLL};
use crate::codec::{b64url, random};
use crate::engine::Core;
use crate::outcome::{BeginVideoPlayback, EndVideoPlayback};
use crate::session::Failure;

impl Core {
    /// An explicit Play on a remote video, as the caller's attempt
    /// `attempt_id`. Joins an ordinary download that already runs, or asks
    /// the cache worker to fetch this row as its one progressive writer,
    /// then waits for the first authenticated group. `Failed` when that
    /// group proved the copy tampered; `Gone` once the attempt was ended
    /// or a newer Play superseded it.
    pub async fn begin_video_playback(
        &self,
        chat_id: &str,
        message_id: &str,
        index: u32,
        attempt_id: &str,
    ) -> BeginVideoPlayback {
        if !attempt::valid(attempt_id) {
            return BeginVideoPlayback::NotFound;
        }
        let admitted = self
            .with_session(|session| {
                Ok((
                    self.admit(session, chat_id, message_id, index)?,
                    Arc::clone(&session.net),
                ))
            })
            .await;
        let (admit, net) = match admitted {
            Ok(admitted) => admitted,
            Err(Failure::State) => return BeginVideoPlayback::NotFound,
            Err(_) => return BeginVideoPlayback::Failed,
        };
        let leases = &self.inner.playback;
        let (opening, answer) = match admit {
            Admit::Answer(answer) => return answer,
            Admit::Whole {
                key,
                transfer_id,
                retry,
                answer,
            } => (
                Opening {
                    key,
                    net,
                    transfer_id,
                    retry,
                    lease: false,
                },
                Some(answer),
            ),
            Admit::Lease { key, transfer_id } => (
                Opening {
                    key,
                    net,
                    transfer_id,
                    retry: false,
                    lease: true,
                },
                None,
            ),
        };
        let key = opening.key.clone();
        let Some((seq, mut closed, released)) = leases.register(attempt_id, opening) else {
            return BeginVideoPlayback::Gone;
        };
        self.lower_demand(released).await;
        if let Some(answer) = answer {
            return answer;
        }
        let outcome = self.stream(seq, &mut closed, &key).await;
        if matches!(outcome, BeginVideoPlayback::Streaming { .. }) {
            return outcome;
        }
        // A superseded attempt leaves the row's ask to the newer Play.
        if !leases.is_open(seq) {
            return BeginVideoPlayback::Gone;
        }
        leases.unask(seq);
        let demand = match outcome {
            // The attempt goes on to the whole copy through its continuation.
            BeginVideoPlayback::Fallback | BeginVideoPlayback::Cached => leases.drop_demand(seq),
            _ => leases.close(seq),
        };
        self.lower_demand(demand).await;
        outcome
    }

    async fn stream(
        &self,
        seq: u64,
        closed: &mut watch::Receiver<bool>,
        key: &FileKey,
    ) -> BeginVideoPlayback {
        let leases = &self.inner.playback;
        let running = match leases.ask(key, seq) {
            Some(Asked::Ordinary) => return BeginVideoPlayback::Fallback,
            Some(Asked::Running(writer)) => Some(writer),
            Some(Asked::Waiting) => None,
            None => return BeginVideoPlayback::Failed,
        };
        if !self.raise_demand(seq, key).await {
            return BeginVideoPlayback::Fallback;
        }
        let deadline = Instant::now() + BEGIN_WAIT;
        let writer = match running {
            Some(writer) => writer,
            None => loop {
                match leases.taken(key, seq) {
                    Some(Some(writer)) => break writer,
                    Some(None) => return BeginVideoPlayback::Fallback,
                    None if Instant::now() < deadline => tokio::select! {
                        () = tokio::time::sleep(POLL) => (),
                        _ = async { closed.wait_for(|closed| *closed).await.is_ok() } => return BeginVideoPlayback::Gone,
                    },
                    None => return BeginVideoPlayback::Fallback,
                }
            },
        };
        leases.note(seq, &writer.transfer, None);
        let mut coverage = writer.transfer.coverage.subscribe();
        // The borrow ends here: no lock guard lives across the next await.
        let checked = tokio::select! {
            checked = tokio::time::timeout_at(deadline, async {
                coverage
                    .wait_for(|held| held.codecs.is_some() || held.end != End::Running)
                    .await
                    .map(|held| (held.codecs.clone().flatten(), held.end))
            }) => checked,
            _ = async { closed.wait_for(|closed| *closed).await.is_ok() } => return BeginVideoPlayback::Gone,
        };
        let Ok(Ok((codecs, end))) = checked else {
            return BeginVideoPlayback::Fallback;
        };
        if writer.transfer.is_tampered() {
            return BeginVideoPlayback::Failed;
        }
        match (codecs, end) {
            (Some(codecs), End::Running | End::Complete) => {
                self.mint(key, writer, codecs, seq).await
            }
            // Any other end (a lost token, a whole part found on disk, an
            // opening that must play whole) leaves the row to task 18.
            _ => BeginVideoPlayback::Fallback,
        }
    }

    /// End the lease or pending attempt `id`: a stopped, hidden or replaced
    /// player gives it back. Its URL answers nothing from then on, its
    /// waiting reads and its Begin return at once, and its demand for the
    /// row is lowered before this answers.
    pub async fn end_video_playback(&self, id: &str) -> EndVideoPlayback {
        let (ended, demand) = self.inner.playback.end(id);
        self.lower_demand(demand).await;
        if ended {
            EndVideoPlayback::Ended
        } else {
            EndVideoPlayback::Gone
        }
    }

    /// A lease for the copy `writer` verified, installed under the session
    /// lock that read the row, so the row cannot change in between: only if
    /// that row still is the writer's exact copy on this session, attempt
    /// `seq` is still the open one on it, and the writer still serves.
    async fn mint(
        &self,
        key: &FileKey,
        writer: Writer,
        codecs: String,
        seq: u64,
    ) -> BeginVideoPlayback {
        let leases = &self.inner.playback;
        let id: [u8; 32] = random();
        let minted = self
            .with_session(|session| {
                let Some(view) = self.lease_view(session, key, &writer, seq)? else {
                    return Ok(Err(BeginVideoPlayback::Fallback));
                };
                let mut state = leases.state.lock().map_err(|_| Failure::State)?;
                if !state.current_on(seq, &session.net) || !writer.transfer.serving() {
                    return Ok(Err(BeginVideoPlayback::Gone));
                }
                let (transfer_id, revoked) = (view.transfer_id.clone(), view.revoked.subscribe());
                let replaced = state.take_lease();
                state.lease = Some(Lease {
                    id,
                    view,
                    used: Instant::now(),
                });
                Ok(Ok((transfer_id, revoked, replaced)))
            })
            .await;
        let (transfer_id, revoked, replaced) = match minted {
            Ok(Ok(minted)) => minted,
            Ok(Err(outcome)) => return outcome,
            Err(_) => return BeginVideoPlayback::Failed,
        };
        leases.note(seq, &writer.transfer, Some(&transfer_id));
        self.expire_idle(id, revoked);
        self.lower_demand(replaced).await;
        BeginVideoPlayback::Streaming {
            playback_id: b64url(&id),
            codecs,
        }
    }
}
