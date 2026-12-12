//! Hold agent files locally until approval, then reserve and resume one sealed
//! transfer: first to the sponsor's room as the review copy of a held file,
//! then to the conversation, the same ciphertext both times
//! (ARCHITECTURE.md §6; docs/guidelines/agents.md A1, A4;
//! envelopes.md E2; delivery.md D11–D13).

mod cleanup;
mod draft;

pub(super) use draft::{Draft, Pointer, Slot, pdf_pages, publish, seal, stage};

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use rusqlite::Connection;

use super::{HostError, hold, send};
use crate::agent_card::Role;
use crate::blob::stall::{Beat, bounded};
use crate::blob::{Auth, BlobError, Source, upload};
use crate::clock::{unix_millis, unix_seconds};
use crate::codec::new_id;
use crate::content::{Body, Envelope};
use crate::engine::Core;
use crate::net::NetError;
use crate::outcome::ServerInfo;
use crate::session::{Failure, Net, Session};
use crate::store::chats::{self, Chat, ChatState};
use crate::store::host_files::{self, Phase, Scope, Work};
use crate::store::host_holds::Outcome;
use crate::store::{StoreError, host_activity, host_holds};

const RETRY: u64 = 5;
/// A turn ends when no piece has finished for this long (delivery.md D12);
/// a whole file may take minutes, paced by the cell.
const TURN: Duration = Duration::from_secs(15);

pub(super) fn release(conn: &Connection, id: &str) -> Result<(), StoreError> {
    host_files::release(conn, id)
}

pub(super) fn discard(conn: &Connection, id: &str) -> Result<(), StoreError> {
    host_files::discard(conn, id)
}

pub(super) fn completed(conn: &Connection, id: &str) -> Result<(), StoreError> {
    host_files::completed(conn, id)
}

impl Core {
    /// Files in this directory are sealed here; their names are core's ids.
    pub(super) fn host_staging(&self) -> PathBuf {
        self.inner
            .settings
            .data_dir
            .join("blobs")
            .join("agent-outgoing")
    }

    pub(crate) async fn run_host_files(&self) {
        let dir = self.host_staging();
        let incoming = self.host_incoming();
        loop {
            let wake = self.inner.host_files_wake.notified();
            let _ = self
                .with_session(|session| Ok(draft::sweep(session.store.conn(), &dir)?))
                .await;
            crate::media::fetch::sweep(&incoming);
            let cleaned = self.cancel_one_host_upload().await.unwrap_or(false);
            let next = self
                .with_session(|session| Ok(host_files::due(session.store.conn(), unix_seconds())?))
                .await;
            if let Ok(Some(work)) = next {
                let attempting = work.phase != Phase::Held && work.not_before <= unix_seconds();
                let beat = Beat::new();
                let turn = self.transfer_host_file(&work, attempting, &beat);
                let settle = match bounded(&beat, TURN, turn).await {
                    Ok(pointer) => Ok(Ok(pointer)),
                    Err(error) => retry_delay(&error).map_or_else(|| Ok(Err(outcome(&error))), Err),
                };
                let delay = match settle {
                    Ok(pointer) => {
                        let finished = match pointer {
                            Ok(pointer) if work.phase == Phase::Review => {
                                self.finish_review(&work, pointer).await
                            }
                            pointer => {
                                let (room, floor) = (&work.scope.room, work.scope.floor);
                                self.finish_host_file(&work.id, room, floor, pointer).await
                            }
                        };
                        if finished.is_ok() {
                            continue;
                        }
                        RETRY
                    }
                    Err(delay) => delay,
                };
                let now = unix_seconds();
                let not_before = if attempting {
                    now.saturating_add(delay).min(i64::MAX as u64)
                } else {
                    work.not_before
                };
                let check_at = now + if attempting { delay.min(RETRY) } else { RETRY };
                if self
                    .with_session(|session| {
                        host_files::defer(session.store.conn(), &work, check_at, not_before)?;
                        Ok(())
                    })
                    .await
                    .is_ok()
                {
                    continue;
                }
            }
            if cleaned {
                continue;
            }
            let _ = tokio::time::timeout(Duration::from_secs(RETRY), wake).await;
        }
    }

    /// A held draft is only checked; the others upload one phase.
    async fn transfer_host_file(
        &self,
        work: &Work,
        attempting: bool,
        beat: &Beat,
    ) -> Result<Pointer, BlobError> {
        let (net, group_id) = self
            .with_session(|session| {
                Ok(authority(session, work).map(|group| (Arc::clone(&session.net), group)))
            })
            .await??;
        // Known off, a held draft is settled too: it can never be sent.
        if matches!(
            self.cached_server_info(),
            ServerInfo::Known { media: false, .. }
        ) {
            return Err(BlobError::Gone);
        }
        if !attempting {
            return Err(BlobError::Interrupted);
        }
        let _permit = net.claim_upload(&work.id).ok_or(BlobError::Interrupted)?;
        match self.server_info().await {
            ServerInfo::Known { media: true, .. } => {}
            ServerInfo::Known { media: false, .. } => return Err(BlobError::Gone),
            ServerInfo::Unreached { .. } => return Err(BlobError::Interrupted),
        }
        let check = || self.check_host_file(work, &net);
        check().await?;
        let reserved;
        let reservation = if let Some(held) = &work.reservation {
            held
        } else {
            let auth = Auth::Agent {
                group_id: group_id.clone(),
            };
            reserved = upload::reserve_signed(&net, &auth, work.total)
                .await
                .map_err(|error| match error {
                    // A lost or malformed successful response can leave only an empty reservation.
                    NetError::Refused { status: 201, .. } | NetError::Unexpected => {
                        BlobError::Interrupted
                    }
                    other => other.into(),
                })?;
            self.with_session(|session| {
                if !Arc::ptr_eq(&session.net, &net) {
                    return Ok(Err(BlobError::Interrupted));
                }
                let conn = session.store.conn();
                if !host_files::reserved(conn, &work.id, work.phase, &reserved)? {
                    host_files::cancel_empty(conn, &reserved.upload_id)?;
                    return Ok(Err(BlobError::Interrupted));
                }
                Ok(Ok(()))
            })
            .await??;
            &reserved
        };
        beat.tick();
        let home = crate::link::address_host(&group_id).ok_or(BlobError::Tampered)?;
        if crate::link::address_host(&reservation.upload_id) != Some(home)
            || crate::link::address_host(&reservation.blob_id) != Some(home)
        {
            return Err(BlobError::Tampered);
        }
        let payload = self
            .with_session(|session| {
                if Arc::ptr_eq(&session.net, &net) {
                    Ok(host_files::payload(session.store.conn(), &work.id)?)
                } else {
                    Ok(None)
                }
            })
            .await?
            .ok_or(BlobError::Interrupted)?;
        let path = draft::staged_file(&self.host_staging(), &work.id, work.total)?;
        upload::fill_checked(
            &net,
            reservation,
            Source::File(&path),
            work.total,
            &|_, _| beat.tick(),
            check,
            false,
        )
        .await?;
        self.check_host_file(work, &net).await?;
        draft::pointer(payload, &reservation.blob_id)
    }

    async fn check_host_file(&self, work: &Work, net: &Net) -> Result<(), BlobError> {
        let result = self
            .with_session(|session| {
                if !std::ptr::eq(session.net.as_ref(), net)
                    || host_files::phase(session.store.conn(), &work.id)? != Some(work.phase)
                {
                    return Ok(Err(BlobError::Interrupted));
                }
                Ok(authority(session, work).map(|_| ()))
            })
            .await?;
        result?;
        self.media_known().then_some(()).ok_or(BlobError::Gone)
    }

    /// The review copy goes into the sponsor's room; the hold that names it
    /// is announced once the cell accepted the copy (`hold::settle_entry`).
    /// It answers nothing there: a reply names a message of the target room.
    async fn finish_review(&self, work: &Work, mut pointer: Pointer) -> Result<(), Failure> {
        pointer.media.reply_to = None;
        let queued = self
            .with_session(|session| {
                let conn = session.store.conn();
                if !host_holds::get(conn, &work.id)?
                    .is_some_and(|held| held.state == host_holds::State::Open)
                {
                    return Err(Failure::State);
                }
                let room = review_room(session, &work.id).map_err(|_| Failure::State)?;
                let blob_id = pointer
                    .media
                    .attachments
                    .first()
                    .map(|file| file.blob_id.clone())
                    .ok_or(Failure::State)?;
                let me = session.me();
                session.save(|tx| {
                    if host_files::phase(tx, &work.id)? != Some(Phase::Review) {
                        return Ok(false);
                    }
                    let packet = Envelope {
                        text_format: pointer.text_format,
                        ..Envelope::new(new_id(), unix_millis(), Body::Media(pointer.media))
                    }
                    .reviewing(&work.id);
                    let bytes = packet.to_bytes().map_err(|_| StoreError::Db)?;
                    let seq = send::enqueue(tx, &room, &me, packet, &bytes)?;
                    // Any other review blob than the one uploaded rolls back.
                    host_files::reviewed(tx, &work.id, &blob_id, seq)?
                        .then_some(true)
                        .ok_or(StoreError::Db)
                })
            })
            .await?;
        if queued {
            self.inner.wake.notify_one();
        }
        Ok(())
    }
}

/// The routing group this phase uploads to: the sponsor room's for a
/// review copy, else the conversation's. Both rooms are checked live.
fn authority(session: &Session, work: &Work) -> Result<String, BlobError> {
    target_authority(session, &work.scope)?;
    if work.phase != Phase::Review {
        return Ok(work.scope.group_id.clone());
    }
    review_room(session, &work.id)?
        .group_id
        .ok_or(BlobError::Gone)
}

/// The hold's own sponsor room, still the one this host may announce in.
fn review_room(session: &Session, id: &str) -> Result<Chat, BlobError> {
    let conn = session.store.conn();
    let private = host_holds::get(conn, id)
        .map_err(Failure::from)?
        .and_then(|held| held.private_chat)
        .ok_or(BlobError::Gone)?;
    let room = hold::sponsor_room(session)?
        .filter(|room| room.id == private && room.state == ChatState::Active)
        .ok_or(BlobError::Gone)?;
    if send::target(session, &room.id, Role::SendFiles).is_err() {
        return Err(BlobError::Gone);
    }
    Ok(room)
}

fn target_authority(session: &Session, scope: &Scope) -> Result<(), BlobError> {
    let Some(agent) = session.agent.as_ref() else {
        return Err(BlobError::Gone);
    };
    if agent.key != scope.agent_key
        || agent.card.expires_at <= unix_seconds()
        || session.net.access_lost()
        || !agent.card.allows(Role::SendFiles)
    {
        return Err(BlobError::Gone);
    }
    let conn = session.store.conn();
    let chat = match send::target(session, &scope.chat_id, Role::SendFiles) {
        Ok(chat) => chat,
        Err(HostError::Unavailable) => {
            // The mailbox may have applied a removal just before disconnecting.
            let Some(chat) = chats::by_id(conn, &scope.chat_id).map_err(Failure::from)? else {
                return Err(BlobError::Gone);
            };
            if !same_room(conn, &chat, scope)? {
                return Err(BlobError::Gone);
            }
            return Err(BlobError::Interrupted);
        }
        Err(_) => return Err(BlobError::Gone),
    };
    if same_room(conn, &chat, scope)? {
        Ok(())
    } else {
        Err(BlobError::Gone)
    }
}

fn same_room(conn: &Connection, chat: &Chat, scope: &Scope) -> Result<bool, BlobError> {
    if chat.state != ChatState::Active
        || chat.mls_group_id != scope.room
        || chat.group_id.as_deref() != Some(scope.group_id.as_str())
    {
        return Ok(false);
    }
    let floor = host_activity::joined_after(conn, &chat.id).map_err(Failure::from)?;
    Ok(floor == scope.floor)
}

/// A refusal the cell paces (`Retry-After`) or a lost connection waits and
/// resumes from the offset; anything else ends the draft.
fn retry_delay(error: &BlobError) -> Option<u64> {
    match error {
        BlobError::Unreachable | BlobError::Interrupted | BlobError::Store | BlobError::Io => {
            Some(RETRY)
        }
        BlobError::Refused {
            status: 408 | 429 | 500..=599,
            retry_after,
            ..
        } => Some(retry_after.unwrap_or(RETRY).max(1)),
        _ => None,
    }
}

/// How a draft that ends here ended: a cell that refused its size says so,
/// from any reservation, since no cell but the home is asked beforehand
/// (D14). The refusal gives no limit.
fn outcome(error: &BlobError) -> Outcome {
    match error {
        BlobError::Refused { status: 413, .. } => Outcome::TooLarge(None),
        _ => Outcome::Failed,
    }
}

#[cfg(test)]
mod tests;
