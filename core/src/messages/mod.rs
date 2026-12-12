//! Replies, reactions, saves and pins, forwards, local deletion and a
//! person's drafts (ARCHITECTURE.md D5, D10, §6; docs/guidelines/text.md
//! T2, T5 and app.md F3; envelopes.md E1; wireframes 2.5, 9.5).

pub(crate) mod drafts;
mod edit;
mod forget;
pub(crate) mod forward;
pub(crate) mod mentions;
pub(crate) mod notify;
pub mod outcome;
pub(crate) mod privacy;
mod reaction;
pub(crate) mod receipts;
pub(crate) mod references;
pub(crate) mod timer;

pub(crate) use edit::receive_mutation;
pub(crate) use forget::forget_here;
pub(crate) use reaction::{IncomingReaction, receive_reaction, valid_emoji};
pub(crate) use references::receive_pin;

use rusqlite::Connection;

use crate::clock::unix_seconds;
use crate::codec::new_id;
use crate::content::{Body, Envelope};
use crate::outcome::{ChatKind, Message};
use crate::store::messages::{self as rows, State, Stored};
use crate::store::{StoreError, chats::Chat, members::Names, outbox, reactions};
use crate::text::format::TextFormat;

#[derive(Clone, Debug, Default)]
pub struct Draft {
    pub text: String,
    pub reply_to: Option<String>,
    pub mentions: Vec<String>,
}

impl From<&str> for Draft {
    fn from(text: &str) -> Self {
        Self {
            text: text.to_owned(),
            reply_to: None,
            mentions: Vec::new(),
        }
    }
}

/// Stores the source row with its format marker and queues the exact
/// envelope carrying both, in the caller's transaction (text.md T5).
#[allow(
    clippy::too_many_arguments,
    reason = "Every text writer passes its own forward, time and agent rules into this one transaction."
)]
pub(crate) fn queue_text(
    tx: &Connection,
    chat: &Chat,
    me: &[u8; 32],
    draft: Draft,
    format: Option<TextFormat>,
    forwarded: bool,
    at: u64,
    without_agents: bool,
) -> Result<Stored, StoreError> {
    queue_text_with(
        tx,
        chat,
        me,
        draft,
        format,
        forwarded,
        at,
        without_agents,
        std::convert::identity,
    )
}

/// [`queue_text`] with `extend` applied to the envelope before it is
/// stored and queued: the private build's sender-approved snapshot
/// (envelopes.md E11) is kept with the row in the same transaction.
#[allow(
    clippy::too_many_arguments,
    reason = "queue_text's rules and the one envelope extension, in one transaction."
)]
fn queue_text_with(
    tx: &Connection,
    chat: &Chat,
    me: &[u8; 32],
    draft: Draft,
    format: Option<TextFormat>,
    forwarded: bool,
    at: u64,
    without_agents: bool,
    extend: impl FnOnce(Envelope) -> Envelope,
) -> Result<Stored, StoreError> {
    let chat_id = &chat.id;
    let Draft {
        text: body,
        reply_to,
        mentions: picks,
    } = draft;
    let mentions = if chat.kind == ChatKind::Group && !forwarded {
        mentions::resolve(tx, chat_id, me, &picks)?
    } else {
        Vec::new()
    };
    let id = new_id();
    let envelope = Envelope::new(
        id.clone(),
        at,
        Body::Text {
            body: body.clone(),
            reply_to: reply_to.clone(),
            mentions,
            forwarded,
        },
    )
    .with_format(format);
    let envelope = extend(envelope);
    let plaintext = envelope.to_bytes().map_err(|_| StoreError::Db)?;
    let stored = rows::insert_text(
        tx,
        chat_id,
        rows::Message {
            id,
            mine: true,
            text: body,
            at,
            state: State::Sending,
            system: None,
            sender: None,
            reply_to,
            forwarded,
            edited_at: None,
            edit_event: None,
            retracted: false,
            expires_at: None,
            mentions_me: false,
        },
        envelope.text_format,
    )?
    .ok_or(StoreError::Db)?;
    #[cfg(feature = "private-link-previews")]
    crate::previews::keep(
        tx,
        chat_id,
        &stored.message.id,
        envelope.link_preview.as_ref(),
    )?;
    outbox::queue_message(
        tx,
        chat_id,
        Some(&stored.message.id),
        &plaintext,
        unix_seconds(),
    )?;
    if without_agents {
        tx.execute(
            "INSERT INTO outbox_without_agents (seq) VALUES (?1)",
            [tx.last_insert_rowid()],
        )?;
    }
    Ok(stored)
}

/// The one validated queue of a person's text, shared by a send and a
/// draft's commit (T2, T5; delivery.md D17): its reply is resolved again in
/// this chat, the row and its exact envelope are queued, and the entry
/// starts never dispatched. `draft.text` is already checked (`checked_text`).
pub(crate) fn queue_person_text(
    tx: &Connection,
    chat: &Chat,
    me: &[u8; 32],
    draft: Draft,
    format: Option<TextFormat>,
    at: u64,
) -> Result<Stored, StoreError> {
    queue_person_text_with(tx, chat, me, draft, format, at, std::convert::identity)
}

/// [`queue_person_text`] with `extend` applied to its envelope.
pub(crate) fn queue_person_text_with(
    tx: &Connection,
    chat: &Chat,
    me: &[u8; 32],
    draft: Draft,
    format: Option<TextFormat>,
    at: u64,
    extend: impl FnOnce(Envelope) -> Envelope,
) -> Result<Stored, StoreError> {
    let reply_to = match draft.reply_to {
        Some(id) if reply_target(tx, &chat.id, &id, at)? => Some(id),
        _ => None,
    };
    let draft = Draft { reply_to, ..draft };
    let stored = queue_text_with(tx, chat, me, draft, format, false, at, false, extend)?;
    outbox::dispatch::track(tx, &chat.id, &stored.message.id)?;
    Ok(stored)
}

/// Whether `id` may be replied to at `now`, by a send, a draft's load or
/// commit, or a revised text alike: a well-formed id of a message still in
/// this chat that is no notice, not deleted and not due. Anything else is
/// dropped, never shown or sent from a copy.
pub(crate) fn reply_target(
    conn: &Connection,
    chat_id: &str,
    id: &str,
    now: u64,
) -> Result<bool, StoreError> {
    Ok(crate::history::valid_message_id(id)
        && rows::visible(conn, chat_id, id, now)?
            .is_some_and(|target| target.message.system.is_none() && !target.message.retracted))
}

pub(crate) fn requires_agent_free(conn: &Connection, seq: i64) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM outbox_without_agents WHERE seq = ?1)")?
        .query_row([seq], |row| row.get(0))?)
}

pub(crate) fn render_one(
    conn: &Connection,
    chat: &Chat,
    me: &[u8; 32],
    stored: &Stored,
) -> Result<Message, StoreError> {
    let names = crate::chats::names(conn, chat)?;
    crate::chats::message_for(conn, chat, stored, &names, me)
}

pub(crate) fn decorate(
    conn: &Connection,
    chat: &Chat,
    me: &[u8; 32],
    names: &Names,
    messages: &mut [Message],
    now: u64,
) -> Result<(), StoreError> {
    if messages.is_empty() {
        return Ok(());
    }
    let ids: Vec<_> = messages.iter().map(|message| message.id.as_str()).collect();
    let mut counts = reactions::counts(conn, &chat.id, &ids, me)?;
    references::mark_pinned(conn, &chat.id, me, messages, now)?;
    for message in messages {
        if let Some(counts) = counts.remove(&message.id) {
            message.reactions = counts
                .into_iter()
                .map(|r| outcome::Reaction {
                    emoji: r.emoji,
                    count: r.count,
                    mine: r.mine,
                })
                .collect();
        }
        if let Some(reply) = &mut message.reply_to
            && let Some(current) = quote(conn, chat, names, &reply.id, now)?
        {
            *reply = current;
        }
    }
    Ok(())
}

/// The quote of message `id` as it stands at `now`, read from the live row
/// and never kept: `None` when it is gone, a notice or due; a deleted one
/// says only that it was deleted.
pub(crate) fn quote(
    conn: &Connection,
    chat: &Chat,
    names: &Names,
    id: &str,
    now: u64,
) -> Result<Option<outcome::ReplyTo>, StoreError> {
    let Some(target) = rows::get(conn, &chat.id, id)? else {
        return Ok(None);
    };
    // A due quote is as gone as a swept one, even before the sweep.
    if target.message.system.is_some() || target.message.expires_at.is_some_and(|at| at <= now) {
        return Ok(None);
    }
    let mut original = target.message;
    let mut reply = outcome::ReplyTo {
        id: id.to_owned(),
        author: None,
        mine: false,
        text: None,
        retracted: false,
        text_version: None,
    };
    if original.retracted {
        reply.retracted = true;
        return Ok(Some(reply));
    }
    reply.mine = original.mine;
    reply.text_version = original.mine.then_some(target.text_version);
    if !original.mine {
        if let Some(sender) = original.sender.as_ref() {
            reply.author = match names.get(sender) {
                Some(name) => name.clone(),
                None => crate::store::members::name(conn, &chat.id, sender)?,
            };
        }
        if reply.author.is_none() && chat.kind == ChatKind::Person {
            reply.author = chat.name.clone().or_else(|| chat.name_from_invite.clone());
        }
    }
    if let Some((end, _)) = original.text.char_indices().nth(140) {
        original.text.truncate(end);
    }
    reply.text = Some(original.text);
    Ok(Some(reply))
}
