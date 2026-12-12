//! Edit and retract a sent text within one day, by its original sender
//! (Q2; ARCHITECTURE.md D10; delivery.md D2; text.md T2, T5; envelopes.md E6;
//! DESIGN.md V7).

use std::collections::HashSet;

use rusqlite::Connection;

use crate::Core;
use crate::clock::{unix_millis, unix_seconds};
use crate::codec::new_id;
use crate::content::{Body, Envelope};
use crate::history::valid_message_id;
use crate::outcome::{Edit, Event, Retract};
use crate::session::{Failure, Session};
use crate::store::chats::{self, Chat, ChatState};
use crate::store::messages::{self, State, Stored};
use crate::store::{StoreError, account, edits, outbox, search};
use crate::text::format::TextFormat;
use crate::text::{MAX_TEXT_BYTES, clean_received_text, clean_text};

pub const EDIT_FOR_MS: u64 = 86_400_000;
const MAX_RETRACTIONS: usize = 200;

fn in_window(at: u64, sent_at: u64) -> bool {
    sent_at
        .checked_sub(at)
        .is_some_and(|age| age <= EDIT_FOR_MS)
}

fn accept(row: &Stored, me: &[u8; 32], sender: &[u8; 32], at: u64) -> bool {
    let message = &row.message;
    let author = if message.mine {
        Some(me)
    } else {
        message.sender.as_ref()
    };
    author == Some(sender) && in_window(message.at, at)
}

fn queue(
    conn: &Connection,
    chat_id: &str,
    id: String,
    at: u64,
    body: Body,
    format: Option<TextFormat>,
) -> Result<(), StoreError> {
    let bytes = Envelope::new(id, at, body)
        .with_format(format)
        .to_bytes()
        .map_err(|_| StoreError::Db)?;
    outbox::queue_message(conn, chat_id, None, &bytes, unix_seconds())
}

fn emit_update(
    conn: &Connection,
    chat: &Chat,
    me: &[u8; 32],
    ids: &[&str],
) -> Result<Vec<Event>, StoreError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let names = crate::chats::names(conn, chat)?;
    let mut messages = Vec::with_capacity(ids.len());
    for id in ids {
        let row = messages::get(conn, &chat.id, id)?.ok_or(StoreError::Db)?;
        messages.push(crate::chats::message_for(conn, chat, &row, &names, me)?);
    }
    Ok(vec![
        Event::MessagesChanged {
            chat_id: chat.id.clone(),
            messages,
        },
        Event::ChatsChanged,
    ])
}

fn owned_sent(row: &Stored) -> bool {
    row.message.mine && row.message.state == State::Sent
}

impl Core {
    pub async fn edit(&self, chat_id: &str, id: &str, text: &str) -> Edit {
        self.edit_formatted(chat_id, id, text, None).await
    }

    /// [`Core::edit`] in the grammar the person chose (text.md T5). The
    /// edit replaces the source and its format together: editing a
    /// formatted text without a format makes it plain.
    pub async fn edit_formatted(
        &self,
        chat_id: &str,
        id: &str,
        text: &str,
        format: Option<TextFormat>,
    ) -> Edit {
        let marker = format.map(u8::from);
        let text = clean_text(text);
        if text.is_empty() {
            return Edit::Empty;
        }
        if text.len() > MAX_TEXT_BYTES {
            return Edit::TooLong;
        }
        if !valid_message_id(id) {
            return Edit::NotFound;
        }
        let saved = self
            .with_session(|session| {
                if session.agent.is_some() {
                    return Err(Failure::Policy);
                }
                let conn = session.store.conn();
                let Some(chat) = chats::by_id(conn, chat_id)?.filter(|chat| {
                    chat.state == ChatState::Active && chat.can_post && chat.group_id.is_some()
                }) else {
                    return Ok((Edit::NotFound, false));
                };
                let Some(target) = edits::text_target(conn, chat_id, id)?
                    .filter(|row| owned_sent(row) && !row.message.retracted)
                else {
                    return Ok((Edit::NotFound, false));
                };
                let at = unix_millis();
                if !in_window(target.message.at, at) {
                    return Ok((Edit::TooLate, false));
                }
                let me = session.identity;
                if target.message.text == text && target.text_format == marker {
                    let message = super::render_one(conn, &chat, &me, &target)?;
                    return Ok((Edit::Ok { message }, false));
                }
                let at = target
                    .message
                    .edited_at
                    .map_or(at, |last| at.max(last.saturating_add(1)))
                    .min(target.message.at.saturating_add(EDIT_FOR_MS));
                let stamp = new_id();
                session.save(|tx| {
                    if !edits::apply(tx, chat_id, id, &text, marker, at, &stamp)? {
                        return Ok((Edit::Failed, false));
                    }
                    queue(
                        tx,
                        chat_id,
                        stamp,
                        at,
                        Body::Edit {
                            target: id.to_owned(),
                            body: text,
                        },
                        format,
                    )?;
                    let current = messages::get(tx, chat_id, id)?.ok_or(StoreError::Db)?;
                    let message = super::render_one(tx, &chat, &me, &current)?;
                    Ok((Edit::Ok { message }, true))
                })
            })
            .await;
        let Ok((outcome, changed)) = saved else {
            return Edit::Failed;
        };
        if changed && let Edit::Ok { message } = &outcome {
            self.inner.wake.notify_one();
            self.emit(Event::MessagesChanged {
                chat_id: chat_id.to_owned(),
                messages: vec![message.clone()],
            });
            self.emit(Event::ChatsChanged);
        }
        outcome
    }

    pub async fn retract(&self, chat_id: &str, message_ids: &[String]) -> Retract {
        if !(1..=MAX_RETRACTIONS).contains(&message_ids.len())
            || !message_ids.iter().all(|id| valid_message_id(id))
        {
            return Retract::NotFound;
        }
        let mut uniq = HashSet::with_capacity(message_ids.len());
        let ids: Vec<_> = message_ids
            .iter()
            .map(String::as_str)
            .filter(|id| uniq.insert(*id))
            .collect();
        let saved = self
            .with_session(|session| {
                if session.agent.is_some() {
                    return Err(Failure::Policy);
                }
                let conn = session.store.conn();
                let Some(chat) = chats::by_id(conn, chat_id)?
                    .filter(|chat| chat.state == ChatState::Active && chat.group_id.is_some())
                else {
                    return Ok((Retract::NotFound, Vec::new()));
                };
                let at = unix_millis();
                let mut targets = Vec::with_capacity(ids.len());
                for id in &ids {
                    let Some(row) = edits::text_target(conn, chat_id, id)?.filter(owned_sent)
                    else {
                        return Ok((Retract::NotFound, Vec::new()));
                    };
                    if row.message.retracted {
                        continue;
                    }
                    if !in_window(row.message.at, at) {
                        return Ok((Retract::TooLate, Vec::new()));
                    }
                    targets.push(*id);
                }
                if targets.is_empty() {
                    return Ok((Retract::Ok { count: 0 }, Vec::new()));
                }
                let me = session.identity;
                let result = session.save(|tx| {
                    for target in &targets {
                        edits::retract(tx, chat_id, target)?;
                    }
                    queue(
                        tx,
                        chat_id,
                        new_id(),
                        at,
                        Body::Retract {
                            targets: targets.iter().map(|id| (*id).to_owned()).collect(),
                        },
                        None,
                    )?;
                    let events = emit_update(tx, &chat, &me, &targets)?;
                    Ok((
                        Retract::Ok {
                            count: targets.len() as u32,
                        },
                        events,
                    ))
                })?;
                let _ = search::optimize(session.store.conn());
                Ok(result)
            })
            .await;
        let Ok((outcome, events)) = saved else {
            return Retract::Failed;
        };
        if !events.is_empty() {
            self.inner.wake.notify_one();
            for event in events {
                self.emit(event)
            }
        }
        outcome
    }
}
pub(crate) fn receive_mutation(
    session: &mut Session,
    chat: &Chat,
    sender: &[u8; 32],
    seq: u64,
    envelope: Envelope,
    may_post: bool,
) -> Result<Vec<Event>, Failure> {
    if envelope.v == crate::content::VERSION {
        match envelope.body {
            Body::Edit { target, body } if may_post => {
                return receive_edit(
                    session,
                    chat,
                    seq,
                    EditFrame {
                        author: sender,
                        id: &envelope.id,
                        sent_at: envelope.sent_at,
                        target: &target,
                        body: &body,
                        text_format: envelope.text_format,
                    },
                );
            }
            Body::Retract { targets } => {
                return receive_retract(session, chat, seq, sender, &targets, envelope.sent_at);
            }
            _ => {}
        }
    }
    session.save(|tx| account::set_since(tx, seq))?;
    Ok(Vec::new())
}

pub(crate) struct EditFrame<'a> {
    pub author: &'a [u8; 32],
    pub id: &'a str,
    pub sent_at: u64,
    pub target: &'a str,
    pub body: &'a str,
    /// The sender's marker as received, kept as is: an unknown one shows
    /// the edited source literally (text.md T5).
    pub text_format: Option<u8>,
}

pub(crate) fn receive_edit(
    session: &mut Session,
    chat: &Chat,
    seq: u64,
    frame: EditFrame<'_>,
) -> Result<Vec<Event>, Failure> {
    let me = session.me();
    let at = frame.sent_at.min(unix_millis());
    let text = clean_received_text(frame.body);
    session.save(|tx| {
        account::set_since(tx, seq)?;
        if text.is_empty() || !valid_message_id(frame.id) || !valid_message_id(frame.target) {
            return Ok(Vec::new());
        }
        if edits::text_target(tx, &chat.id, frame.target)?
            .is_some_and(|row| accept(&row, &me, frame.author, at))
            && edits::apply(
                tx,
                &chat.id,
                frame.target,
                &text,
                frame.text_format,
                at,
                frame.id,
            )?
        {
            return emit_update(tx, chat, &me, &[frame.target]);
        }
        Ok(Vec::new())
    })
}

pub(crate) fn receive_retract(
    session: &mut Session,
    chat: &Chat,
    seq: u64,
    sender: &[u8; 32],
    targets: &[String],
    at: u64,
) -> Result<Vec<Event>, Failure> {
    let me = session.me();
    let at = at.min(unix_millis());
    let events = session.save(|tx| {
        account::set_since(tx, seq)?;
        if targets.len() > MAX_RETRACTIONS || !targets.iter().all(|id| valid_message_id(id)) {
            return Ok(Vec::new());
        }
        let mut changed = Vec::new();
        for target in targets {
            if edits::text_target(tx, &chat.id, target)?
                .is_some_and(|row| accept(&row, &me, sender, at))
                && edits::retract(tx, &chat.id, target)?
            {
                changed.push(target.as_str());
            }
        }
        emit_update(tx, chat, &me, &changed)
    })?;
    if !events.is_empty() {
        let _ = search::optimize(session.store.conn());
    }
    Ok(events)
}

#[cfg(test)]
mod tests;
