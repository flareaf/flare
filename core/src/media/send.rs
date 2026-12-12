//! Queue and cancel attachment drafts (docs/guidelines/delivery.md D11–D13;
//! docs/guidelines/envelopes.md E2, E6; docs/guidelines/text.md T2, T5;
//! wireframe 9.3).

use rusqlite::Connection;

use super::MAX_FILES;
use super::intake::{Completed, IntakeError};
use super::outcome::{CancelMedia, SendMedia};
use crate::clock::{unix_millis, unix_seconds};
use crate::codec::new_id;
use crate::engine::{Core, Loaded};
use crate::messages::render_one;
use crate::outcome::{Event, Message};
use crate::store::attachments::outgoing;
use crate::store::chats::{self, Chat, ChatState};
use crate::store::messages::{self, State};
use crate::store::{StoreError, contacts, forgotten};
use crate::text::format::TextFormat;
use crate::text::{MAX_TEXT_BYTES, clean_text};

pub(crate) enum Origin {
    Draft,
    Forwarded { without_agents: bool },
}

/// A caption's cleaned source and the grammar it was written in (text.md
/// T5). The marker is kept only with a caption.
pub(crate) struct Caption {
    pub text: String,
    pub format: Option<TextFormat>,
}

/// What a media message carries beyond its files and caption: the message
/// it answers, the members it names (resolved keys) and whether it is a
/// long form (envelopes.md E10).
#[derive(Default)]
pub(crate) struct Thread {
    pub reply_to: Option<String>,
    pub mentions: Vec<String>,
    pub long_form: bool,
}

impl Core {
    /// Transfers must have finished intake for this exact chat. No upload starts
    /// until the message and all its ciphertext files have durable owners.
    pub async fn send_media(
        &self,
        chat_id: &str,
        transfer_ids: &[String],
        caption: &str,
    ) -> SendMedia {
        self.send_media_formatted(chat_id, transfer_ids, caption, None)
            .await
    }

    /// [`Core::send_media`] with the caption in the grammar the person
    /// chose; the transfers are authorized exactly as without it.
    pub async fn send_media_formatted(
        &self,
        chat_id: &str,
        transfer_ids: &[String],
        caption: &str,
        format: Option<TextFormat>,
    ) -> SendMedia {
        if !self.media_known() {
            return SendMedia::MediaOff;
        }
        if !(1..=MAX_FILES).contains(&transfer_ids.len()) {
            return SendMedia::Failed;
        }
        let caption = clean_text(caption);
        if caption.len() > MAX_TEXT_BYTES {
            return SendMedia::TooLong;
        }
        let caption = Caption {
            format: format.filter(|_| !caption.is_empty()),
            text: caption,
        };
        let (mut guard, loaded) = self.session().await;
        let (Loaded::Ready, Some(session)) = (loaded, guard.as_mut()) else {
            return SendMedia::Failed;
        };
        if !self.media_known() {
            return SendMedia::MediaOff;
        }
        if session.agent.is_some() {
            return SendMedia::Failed;
        }
        let conn = session.store.conn();
        let chat = match chats::by_id(conn, chat_id) {
            Ok(Some(chat)) if chat.group_id.is_some() => chat,
            Ok(_) => return SendMedia::NotFound,
            Err(_) => return SendMedia::Failed,
        };
        if !can_post(conn, &chat).unwrap_or(false) {
            return SendMedia::Failed;
        }
        let items = match self.inner.intakes.take(chat_id, transfer_ids) {
            Ok(items) => items,
            Err(IntakeError::Unknown) => return SendMedia::Unknown,
            Err(_) => return SendMedia::Failed,
        };
        let me = session.identity;
        let Ok(message) = session.save(|tx| {
            queue_media(
                tx,
                &chat,
                &me,
                &items,
                caption,
                Origin::Draft,
                unix_millis(),
                Thread::default(),
            )
        }) else {
            return SendMedia::Failed;
        };
        commit_staged(items);
        drop(guard);
        self.emit(Event::MessagesChanged {
            chat_id: chat_id.to_owned(),
            messages: vec![message.clone()],
        });
        self.emit(Event::ChatsChanged);
        self.inner.media_wake.notify_one();
        SendMedia::Queued { message }
    }

    /// Cancellation stops at the outbox boundary. Once queued there, an
    /// in-flight MLS send may already be visible to the other devices.
    pub async fn cancel_media(&self, chat_id: &str, message_id: &str) -> CancelMedia {
        let cancelled = self
            .with_session(|session| {
                if session.agent.is_some() {
                    return Ok(false);
                }
                let removed = session.save(|tx| {
                    if !outgoing::can_cancel(tx, chat_id, message_id)? {
                        return Ok(false);
                    }
                    let removed =
                        forgotten::forget(tx, chat_id, &[message_id.to_owned()], unix_seconds())?;
                    Ok(!removed.is_empty())
                })?;
                if removed {
                    // Also clean up when the host isn't running the worker yet.
                    // The durable garbage entries survive any filesystem failure.
                    let _ = super::worker::collect_garbage(session, &self.media_staging());
                }
                Ok(removed)
            })
            .await;
        match cancelled {
            Ok(true) => {
                self.inner.media_wake.notify_one();
                self.emit(Event::MessagesRemoved {
                    chat_id: chat_id.to_owned(),
                    message_ids: vec![message_id.to_owned()],
                });
                self.emit(Event::ChatsChanged);
                CancelMedia::Cancelled
            }
            Ok(false) => CancelMedia::NotFound,
            Err(_) => CancelMedia::Failed,
        }
    }
}

/// Local posting eligibility; the ordinary outbox checks key-change holds and
/// agent consent against the authenticated MLS epoch before sending the pointer.
pub(crate) fn can_post(conn: &Connection, chat: &Chat) -> Result<bool, StoreError> {
    if chat.internal || chat.state != ChatState::Active || !chat.can_post || chat.group_id.is_none()
    {
        return Ok(false);
    }
    let blocked = match &chat.contact_id {
        Some(id) => contacts::by_id(conn, id)?.is_some_and(|contact| contact.blocked),
        None => false,
    };
    Ok(!blocked)
}

/// Queue staged attachments in the caller's transaction; it owns their guards.
/// The caption's marker is stored with its source for the worker to send,
/// and the reply, mentions and long form ride with the rows until then.
#[allow(
    clippy::too_many_arguments,
    reason = "Every media writer passes its own origin, time and thread into this one transaction."
)]
pub(crate) fn queue_media(
    tx: &Connection,
    chat: &Chat,
    me: &[u8; 32],
    items: &[Completed],
    caption: Caption,
    origin: Origin,
    at: u64,
    thread: Thread,
) -> Result<Message, StoreError> {
    let mut stored = messages::insert_text(
        tx,
        &chat.id,
        messages::Message {
            id: new_id(),
            mine: true,
            text: caption.text,
            at,
            state: State::Sending,
            system: None,
            sender: None,
            reply_to: thread.reply_to,
            forwarded: matches!(origin, Origin::Forwarded { .. }),
            mentions_me: false,
            edited_at: None,
            edit_event: None,
            retracted: false,
            expires_at: None,
        },
        caption.format.map(u8::from),
    )?
    .ok_or(StoreError::Db)?;
    let document = outgoing::Outgoing {
        long_form: thread.long_form,
        mentions: &thread.mentions,
    };
    outgoing::insert(tx, &chat.id, &stored.message.id, at, items, document)?;
    if matches!(
        origin,
        Origin::Forwarded {
            without_agents: true
        }
    ) {
        outgoing::require_no_agents(tx, &chat.id, &stored.message.id)?;
    }
    stored.has_attachments = true;
    render_one(tx, chat, me, &stored)
}

/// SQLCipher now owns the files: disarm their deletion guards.
pub(crate) fn commit_staged(items: Vec<Completed>) {
    for item in items {
        item.staged.commit();
    }
}
