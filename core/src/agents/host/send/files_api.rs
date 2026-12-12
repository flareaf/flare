//! One file intent survives sponsor approval, offset upload, and the real
//! MLS send receipt: any size the cell stores, sealed from its source into
//! a staged file, a held one first sent whole to the sponsor
//! (ARCHITECTURE.md §6; agents.md A1; delivery.md D11–D17; envelopes.md E2).

use std::path::Path;

use super::super::files::{self, Draft, Pointer, Slot};
use super::super::{HostError, HostFileInput, HostRead, HostSend, hold};
use super::files_limit::fits;
use super::queue;
use crate::agent_card::Role;
use crate::agents::held_preview::FileDraft;
use crate::clock::unix_millis;
use crate::codec::new_id;
use crate::content::{Body, DocumentMeta, Envelope};
use crate::engine::Core;
use crate::session::{Failure, Session};
use crate::store::host_files::{self, MAX_UNSETTLED, Phase};
use crate::store::host_holds::Outcome;
use crate::store::{StoreError, host_activity, host_holds};

impl Core {
    /// The one entry for every file an agent sends. What
    /// [`Core::host_file_preflight`] checks is checked before anything is
    /// staged, and again before the draft is; a slot is taken before the
    /// source is read once, on a blocking thread, into ciphertext. A held
    /// file waits for its sponsor, who first receives it whole; a direct one
    /// still uploading at the deadline is `Sending`, its outcome a receipt
    /// under the same id.
    pub async fn host_file_send(&self, chat: &str, input: HostFileInput) -> HostSend {
        let size = input.source.len();
        if let Err(outcome) = self.host_file_preflight(chat, Some(size)).await {
            return outcome;
        }
        let caption = input.caption.as_deref();
        let Some(description) = FileDraft::new(&input.name, &input.media_type, size, caption)
        else {
            return HostSend::Refused;
        };
        let mut document = input.document;
        let (dir, id) = (self.host_staging(), new_id());
        let slot = match self
            .with_session(|session| Ok(Slot::take(session.store.conn(), &dir, &id)?))
            .await
        {
            Ok(Some(slot)) => slot,
            Ok(None) => return HostSend::Failed(HostError::Busy),
            Err(_) => return HostSend::Failed(HostError::Unavailable),
        };
        let mut source = input.source;
        let media_type = input.media_type;
        // The slot travels with the work: a cancelled call still frees it,
        // and removes what was sealed, once the read ends.
        let sealed = tokio::task::spawn_blocking(move || {
            let pages = files::pdf_pages(&mut source, &media_type);
            let sealed = files::seal(&slot, source);
            (slot, pages, sealed)
        })
        .await;
        let (slot, pages, sealed) = match sealed {
            Ok((slot, pages, Ok(sealed))) => (slot, pages, sealed),
            Ok((_, _, Err(error))) => return HostSend::Failed(error),
            Err(_) => return HostSend::Failed(HostError::Unavailable),
        };
        // Only core's own count names pages, never the caller.
        if let Some(meta) = document.as_mut() {
            meta.pages = pages;
        } else if pages.is_some() {
            document = Some(DocumentMeta {
                pages,
                ..DocumentMeta::default()
            });
        }
        let Ok(document) = document.as_ref().map(serde_json::to_string).transpose() else {
            return HostSend::Failed(HostError::Unavailable);
        };
        // The home cell may have changed while the source was read.
        let limit = match self.file_limit(chat).await {
            Ok(limit) => limit,
            Err(outcome) => return outcome,
        };
        if let Err(outcome) = fits(limit, size) {
            return outcome;
        }
        let draft = Draft {
            description,
            sealed,
            text_format: input.text_format.map(u8::from),
            document,
            reply_to: input.reply_to,
        };
        let staged = self
            .with_session(|session| stage(session, chat, &id, &draft, (&dir, &input.consumer)))
            .await;
        drop(slot);
        let held = match staged {
            Ok(Ok(held)) => held,
            Ok(Err(error)) => return HostSend::Failed(error),
            Err(_) => return HostSend::Failed(HostError::Unavailable),
        };
        self.inner.host_files_wake.notify_one();
        if held {
            return HostSend::Held { send_id: id };
        }
        let sent = self
            .await_send(
                HostSend::Sent {
                    message_id: id.clone(),
                },
                HostSend::Sending {
                    send_id: id.clone(),
                },
                |conn| {
                    use host_holds::State;
                    Ok(match host_holds::state(conn, &id)? {
                        Some(State::Sent) => Some(true),
                        None | Some(State::Declined) => Some(false),
                        _ => None,
                    })
                },
            )
            .await;
        if sent != HostSend::Refused {
            return sent;
        }
        // A cell that refused the size says why, as the receipt does.
        let outcome = self
            .with_session(|session| Ok(host_holds::outcome(session.store.conn(), &id)?))
            .await;
        match outcome {
            Ok(Some(Outcome::TooLarge(max))) => HostSend::Failed(HostError::TooLarge { max }),
            _ => sent,
        }
    }

    pub(crate) async fn finish_host_file(
        &self,
        id: &str,
        group: &[u8],
        floor: i64,
        pointer: Result<Pointer, Outcome>,
    ) -> Result<(), Failure> {
        let (queued, event) = self
            .with_session(|session| {
                let conn = session.store.conn();
                let Some(held) = host_holds::get(conn, id)? else {
                    session.save(|tx| files::discard(tx, id))?;
                    return Ok((false, None));
                };
                if held.group != group || held.joined_after != floor {
                    return Err(Failure::State);
                }
                let me = session.me();
                let mut refused = Outcome::Failed;
                let accepted = if let Some(pointer) = pointer
                    .map_err(|outcome| refused = outcome)
                    .ok()
                    .filter(|_| self.media_known() && held.state == host_holds::State::Approved)
                {
                    let chat = match queue::target(session, &held.chat, Role::SendFiles) {
                        Ok(chat) => Some(chat),
                        Err(HostError::Unavailable) => return Err(Failure::State),
                        Err(_) => None,
                    };
                    match chat {
                        Some(chat)
                            if pointer.media.attachments.len() == 1
                                && chat.mls_group_id == group
                                && host_activity::joined_after(conn, &chat.id)? == floor
                                && host_files::can_finish(
                                    conn,
                                    id,
                                    &chat,
                                    &me,
                                    floor,
                                    &pointer.media.attachments[0].blob_id,
                                )?
                                // A reply whose message is gone refuses, as
                                // a held text's does.
                                && pointer.media.reply_to.as_deref().map_or(
                                    Ok(true),
                                    |target| {
                                        reply_live(conn, &chat.id, target)
                                    },
                                )? =>
                        {
                            Some((chat, pointer))
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                session.save(|tx| {
                    if let Some((chat, pointer)) = accepted {
                        let packet = Envelope {
                            text_format: pointer.text_format,
                            ..Envelope::new(
                                id.to_owned(),
                                unix_millis(),
                                Body::Media(pointer.media),
                            )
                        };
                        let bytes = packet.to_bytes().map_err(|_| StoreError::Db)?;
                        let seq = queue::enqueue(tx, &chat, &me, packet, &bytes)?;
                        host_holds::queued(tx, id, seq)?;
                        files::completed(tx, id)?;
                        Ok((true, None))
                    } else {
                        Ok((false, hold::finish_event(hold::settle(tx, id, refused)?)))
                    }
                })
            })
            .await?;
        self.inner.host_settled.notify_waiters();
        if let Some(event) = event {
            self.emit(event);
        }
        if queued {
            self.inner.wake.notify_one();
        }
        Ok(())
    }
}

/// The hold and the draft together, with the sealed file becoming the
/// draft's in the same transaction. A held file is announced only once its
/// review copy is accepted. `consumer` is who hears how it ends.
fn stage(
    session: &mut Session,
    chat: &str,
    id: &str,
    draft: &Draft,
    (dir, consumer): (&Path, &str),
) -> Result<HostRead<bool>, Failure> {
    let chat = match queue::target(session, chat, Role::SendFiles) {
        Ok(chat) => chat,
        Err(error) => return Ok(Err(error)),
    };
    // A reply answers a message the agent can see in this conversation,
    // as a text's does.
    if let Some(target) = &draft.reply_to
        && !reply_live(session.store.conn(), &chat.id, target)?
    {
        return Ok(Err(HostError::NoSuchMessage));
    }
    let at = unix_millis();
    let direct = hold::direct(session, &chat, at / 1_000)?;
    let private = if direct {
        None
    } else {
        let Some(private) = hold::sponsor_room(session)? else {
            return Ok(Err(HostError::Unavailable));
        };
        Some(private)
    };
    session.save(|tx| {
        if host_files::count(tx)? >= MAX_UNSETTLED {
            return Ok(Err(HostError::Busy));
        }
        let floor = host_activity::joined_after(tx, &chat.id)?;
        let phase = if let Some(private) = &private {
            hold::open(tx, private, &chat, id, None)?;
            Phase::Review
        } else {
            host_holds::insert(
                tx,
                host_holds::New {
                    id,
                    chat: &chat.id,
                    group: &chat.mls_group_id,
                    joined_after: floor,
                    private_chat: None,
                    packet: None,
                },
            )?;
            Phase::Target
        };
        host_holds::set_consumer(tx, id, consumer)?;
        files::stage(tx, id, &chat, floor, draft, phase)?;
        files::publish(dir, id)?;
        Ok(Ok(!direct))
    })
}

/// Whether `target` is still a message a reply may name in `chat`: one the
/// agent may see since it joined, and one the app would still answer, not
/// retracted, deleted or due to expire even if not yet swept.
pub(in crate::agents::host) fn reply_live(
    conn: &rusqlite::Connection,
    chat: &str,
    target: &str,
) -> Result<bool, StoreError> {
    Ok(host_activity::message_visible(conn, chat, target)?
        && crate::messages::reply_target(conn, chat, target, unix_millis())?)
}
