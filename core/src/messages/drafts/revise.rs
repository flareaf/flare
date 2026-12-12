//! New words for a failed text the cell provably never took
//! (docs/guidelines/delivery.md D15–D17; docs/guidelines/text.md T2, T5;
//! docs/guidelines/app.md F3). Only my ordinary text qualifies, and only
//! while its queue records that no post of it was ever allowed out or the
//! cell itself refused every one; anything that may have reached the cell
//! keeps its bytes and is only retried. The message keeps its id, place,
//! sent time and expiry; the new bytes get a new key and go out once.

use rusqlite::Connection;

use crate::chats::{Refusal, checked_text, person_text_chat};
use crate::clock::{unix_millis, unix_seconds};
use crate::content::{Body, Envelope};
use crate::engine::{Core, Loaded};
use crate::messages::{mentions, reply_target};
use crate::outcome::{ChatKind, Event, Message, ReviseText};
use crate::store::StoreError;
use crate::store::chats::Chat;
use crate::store::messages::{self, State};
use crate::store::outbox::{self, dispatch};
use crate::text::format::TextFormat;

impl Core {
    /// Replaces the words of my failed text `message_id`, at the version
    /// `revision` its view showed, with `text`, its `mentions` resolved
    /// again, and sends it once more.
    pub async fn revise_failed_text(
        &self,
        chat_id: &str,
        message_id: &str,
        revision: u64,
        text: &str,
        text_format: Option<TextFormat>,
        mentions: &[String],
    ) -> ReviseText {
        let (mut guard, loaded) = self.session().await;
        let (Loaded::Ready, Some(session)) = (loaded, guard.as_mut()) else {
            return ReviseText::Failed;
        };
        let chat = match person_text_chat(session, chat_id) {
            Ok(chat) => chat,
            Err(Refusal::Removed) => return ReviseText::Removed,
            Err(Refusal::NotAllowed) => return ReviseText::NotAllowed,
            Err(Refusal::NotFound) => return ReviseText::NotFound,
            Err(Refusal::Empty | Refusal::TooLong | Refusal::Failed) => {
                return ReviseText::Failed;
            }
        };
        let text = match checked_text(text) {
            Ok(text) => text,
            Err(Refusal::TooLong) => return ReviseText::TooLong,
            Err(_) => return ReviseText::Empty,
        };
        let me = session.identity;
        let words = Words {
            version: revision,
            text,
            text_format,
            mentions,
        };
        let revised = session.save(|tx| revise(tx, &chat, &me, message_id, words));
        drop(guard);
        match revised {
            Ok((ReviseText::Queued { message }, quoting)) => {
                self.queued_text(chat_id, &message);
                // Replies quoting it show the new words.
                if !quoting.is_empty() {
                    self.emit(Event::MessagesChanged {
                        chat_id: chat_id.to_owned(),
                        messages: quoting,
                    });
                }
                ReviseText::Queued { message }
            }
            Ok((outcome, _)) => outcome,
            Err(_) => ReviseText::Failed,
        }
    }
}

struct Words<'a> {
    /// The failed version the person saw.
    version: u64,
    text: String,
    text_format: Option<TextFormat>,
    mentions: &'a [String],
}

/// In one transaction: the row and its queue entry are read, the delivery
/// evidence checked, and both replaced only if nothing changed between.
/// With a queued revision come the messages quoting it, read again.
fn revise(
    tx: &Connection,
    chat: &Chat,
    me: &[u8; 32],
    message_id: &str,
    words: Words<'_>,
) -> Result<(ReviseText, Vec<Message>), StoreError> {
    let Some(stored) = messages::get(tx, &chat.id, message_id)? else {
        return Ok((ReviseText::Unavailable, Vec::new()));
    };
    let row = &stored.message;
    if !row.mine
        || row.system.is_some()
        || row.retracted
        || row.forwarded
        || row.edit_event.is_some()
        || row.state != State::Failed
        || stored.has_attachments
        || stored.has_card
        || row.expires_at.is_some_and(|at| at <= unix_millis())
    {
        return Ok((ReviseText::Unavailable, Vec::new()));
    }
    let Some(entry) = outbox::for_message(tx, &chat.id, message_id)? else {
        return Ok((ReviseText::Unavailable, Vec::new()));
    };
    if !matches!(
        dispatch::state(tx, entry.seq)?,
        Some(dispatch::Dispatch::Never | dispatch::Dispatch::Refused)
    ) {
        return Ok((ReviseText::Unknown, Vec::new()));
    }
    // A newer version than the one seen: its words are not replaced.
    if u64::try_from(entry.seq).ok() != Some(words.version) {
        return Ok((ReviseText::Stale, Vec::new()));
    }
    let Some(Envelope {
        id,
        sent_at,
        body:
            Body::Text {
                reply_to,
                forwarded: false,
                ..
            },
        ..
    }) = entry
        .plaintext
        .as_deref()
        .and_then(|bytes| Envelope::from_bytes(bytes).ok())
    else {
        return Ok((ReviseText::Unavailable, Vec::new()));
    };
    // The reply and the mentions are resolved again, as a send's are.
    let reply_to = match reply_to {
        Some(target) if reply_target(tx, &chat.id, &target, unix_millis())? => Some(target),
        _ => None,
    };
    let mentions = if chat.kind == ChatKind::Group {
        mentions::resolve(tx, &chat.id, me, words.mentions)?
    } else {
        Vec::new()
    };
    let envelope = Envelope::new(
        id,
        sent_at,
        Body::Text {
            body: words.text.clone(),
            reply_to: reply_to.clone(),
            mentions,
            forwarded: false,
        },
    )
    .with_format(words.text_format);
    let plaintext = envelope.to_bytes().map_err(|_| StoreError::Db)?;
    let replaced = dispatch::replace(
        tx,
        &dispatch::Replacement {
            chat_id: &chat.id,
            message_id,
            version: words.version,
            plaintext: &plaintext,
            text: &words.text,
            text_format: envelope.text_format,
            reply_to: reply_to.as_deref(),
            now: unix_seconds(),
        },
    )?;
    if replaced.is_none() {
        return Ok((ReviseText::Unknown, Vec::new()));
    }
    let stored = messages::get(tx, &chat.id, message_id)?.ok_or(StoreError::Db)?;
    let names = crate::chats::names(tx, chat)?;
    let message = crate::chats::message_for(tx, chat, &stored, &names, me)?;
    let mut quoting = Vec::new();
    for id in quoting_ids(tx, &chat.id, message_id, unix_millis())? {
        if let Some(row) = messages::get(tx, &chat.id, &id)? {
            quoting.push(crate::chats::message_for(tx, chat, &row, &names, me)?);
        }
    }
    Ok((ReviseText::Queued { message }, quoting))
}

/// The messages in `chat_id` replying to `message_id` that are not yet due.
fn quoting_ids(
    tx: &Connection,
    chat_id: &str,
    message_id: &str,
    now: u64,
) -> Result<Vec<String>, StoreError> {
    let mut statement = tx.prepare_cached(
        "SELECT id FROM messages WHERE chat_id = ?1 AND reply_to = ?2
             AND (expires_at IS NULL OR expires_at > ?3)",
    )?;
    let ids = statement
        .query_map(
            rusqlite::params![chat_id, message_id, crate::store::sql_uint(now)?],
            |row| row.get(0),
        )?
        .collect::<Result<_, _>>()?;
    Ok(ids)
}
