//! Read receipts and separate account-own read positions (Q13; ARCHITECTURE.md
//! D5, D10; docs/guidelines/delivery.md D2; wireframes 2.4, 7.4).

use rusqlite::Connection;
use serde::Deserialize;

use crate::clock::{unix_millis, unix_seconds};
use crate::codec::new_id;
use crate::content::{Body, Envelope, Sync, SyncRead};
use crate::history::valid_message_id;
use crate::outcome::{ChatKind, Event, Message, MessageState};
use crate::session::{Failure, Session};
use crate::store::chats::{self, Chat, ChatState};
use crate::store::{StoreError, account, messages, outbox, reads, receipts};

use super::privacy::receipts_on;

pub(crate) const MAX_RECEIPT_PEOPLE: u32 = 32;

fn eligible(chat: &Chat) -> bool {
    !chat.internal
        && chat.state == ChatState::Active
        && match chat.kind {
            ChatKind::Person => chat.peer_identity.is_some(),
            ChatKind::Group => (2..=MAX_RECEIPT_PEOPLE).contains(&chat.people),
            ChatKind::Agent => false,
        }
}

fn readers(conn: &Connection, chat: &Chat, me: &[u8; 32]) -> Result<Vec<[u8; 32]>, StoreError> {
    match chat.kind {
        ChatKind::Person => Ok(chat
            .peer_identity
            .as_deref()
            .and_then(|key| <[u8; 32]>::try_from(key).ok())
            .filter(|key| key != me)
            .into_iter()
            .collect()),
        ChatKind::Group => receipts::group_readers(conn, &chat.id, me),
        ChatKind::Agent => Ok(Vec::new()),
    }
}

pub(crate) fn after_read(
    tx: &Connection,
    chat: &Chat,
    advance: reads::Advance,
) -> Result<bool, StoreError> {
    let Some(delivery_id) = &chat.group_id else {
        return Ok(false);
    };
    let now = unix_millis();
    let receipt = match advance.received_id {
        Some(read_through) if eligible(chat) && receipts_on(tx)? => Some(read_through),
        _ => None,
    };
    let own = crate::own::queue(
        tx,
        &Envelope::new(
            new_id(),
            now,
            Body::Sync(Sync {
                reads: vec![SyncRead {
                    group_id: delivery_id.clone(),
                    message_id: advance.message_id,
                }],
                ..Sync::default()
            }),
        ),
    )?;
    let queued = receipt.is_some();
    if let Some(read_through) = receipt {
        let bytes = Envelope::new(new_id(), now, Body::Receipt { read_through })
            .to_bytes()
            .map_err(|_| StoreError::Db)?;
        outbox::queue_message(tx, &chat.id, None, &bytes, unix_seconds())?;
    }
    Ok(own || queued)
}

pub(crate) fn apply_reads(tx: &Connection, incoming: &[SyncRead]) -> Result<bool, StoreError> {
    let mut changed = false;
    for read in incoming {
        if valid_message_id(&read.message_id)
            && let Some(chat) = chats::by_group(tx, &read.group_id)?.filter(|chat| !chat.internal)
        {
            changed |= reads::mark_read_through(tx, &chat.id, &read.message_id)?;
        }
    }
    Ok(changed)
}

fn readable_marker(message: &Message) -> bool {
    message.mine
        && message.state == MessageState::Sent
        && message.system.is_none()
        && !message.retracted
}

fn show_through(messages: &mut [Message], through: i64, at: u64) {
    for message in messages {
        if message.order <= through && readable_marker(message) {
            message.state = MessageState::Read;
            message.read_at = Some(at);
        }
    }
}

pub(crate) fn state_of(
    conn: &Connection,
    chat: &Chat,
    me: &[u8; 32],
    messages: &mut [Message],
) -> Result<(), StoreError> {
    if eligible(chat)
        && messages.iter().any(readable_marker)
        && receipts_on(conn)?
        && let Some((through, at)) =
            receipts::read_through(conn, &chat.id, &readers(conn, chat, me)?)?
    {
        show_through(messages, through, at);
    }
    Ok(())
}

pub(crate) fn receive(
    session: &mut Session,
    chat: &Chat,
    seq: u64,
    sender: &[u8; 32],
    message_id: &str,
    sent_at: u64,
) -> Result<Vec<Event>, Failure> {
    let me = session.identity;
    let at = sent_at.min(unix_millis());
    let changed = session.save(|tx| {
        account::set_since(tx, seq)?;
        if !eligible(chat) || !valid_message_id(message_id) || at == 0 || sender == &me {
            return Ok(None);
        }
        let people = readers(tx, chat, &me)?;
        if !people.contains(sender) {
            return Ok(None);
        }
        let showing = receipts_on(tx)?;
        let before = if showing {
            receipts::read_through(tx, &chat.id, &people)?
        } else {
            None
        };
        if !receipts::record(tx, &chat.id, sender, message_id, at)? || !showing {
            return Ok(None);
        }
        let Some((through, completed_at)) = receipts::read_through(tx, &chat.id, &people)? else {
            return Ok(None);
        };
        let after = before.map_or(i64::MIN, |(through, _)| through);
        if after >= through {
            return Ok(None);
        }
        let page = messages::newly_read(tx, &chat.id, after, through)?;
        if page.is_empty() {
            return Ok(None);
        }
        Ok(Some((page, through, completed_at)))
    })?;
    let Some((page, through, at)) = changed else {
        return Ok(Vec::new());
    };
    let names = crate::chats::names(session.store.conn(), chat)?;
    let mut messages = crate::chats::page_messages(session, chat, &page, &names)?;
    show_through(&mut messages, through, at);
    Ok(vec![Event::MessagesChanged {
        chat_id: chat.id.clone(),
        messages,
    }])
}

pub(crate) fn disallowed_outbox(
    conn: &Connection,
    chat: &Chat,
    plaintext: &[u8],
) -> Result<bool, StoreError> {
    #[derive(Deserialize)]
    struct FrameKind<'a> {
        kind: &'a str,
    }
    let is_receipt =
        serde_json::from_slice::<FrameKind<'_>>(plaintext).is_ok_and(|body| body.kind == "receipt");
    Ok(is_receipt && (!eligible(chat) || !receipts_on(conn)?))
}

#[cfg(test)]
mod tests;
