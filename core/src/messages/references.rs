//! Private saves and shared pins (ARCHITECTURE.md §1, D10; docs/guidelines/
//! envelopes.md E1–E3; docs/guidelines/app.md F2, F3, F6). A save is a row
//! on this device and nothing else: no outbox item, no sync, no copy. A
//! pin is an authenticated MLS action naming only its target and the desired
//! state, open to a person's device that may post in an active conversation
//! between people. It is checked when queued, before sealing and right
//! before every post. Every device orders pins by the stamp the action
//! carries, the sender's included, and refuses one stamped too far ahead of
//! its cell-corrected clock; a pin is sealed only once this session knows
//! the cell's time, restamped first if its queued stamp would be refused.
//! The sender's own action shows while it is sent and is settled by the
//! cell's answer or its own echo.

mod delivery;
mod list;
pub(crate) use delivery::{Handoff, Seal, accepted, before_seal, discard, echoed, handoff};
#[cfg(any(test, feature = "test-clock"))]
mod seams;
#[cfg(any(test, feature = "test-clock"))]
pub(crate) use seams::Seams;

use rusqlite::Connection;

use crate::Core;
use crate::clock::{unix_millis, unix_seconds};
use crate::codec::new_id;
use crate::content::{Body, Envelope};
use crate::history::valid_message_id;
use crate::outcome::{ChatKind, Event, Message, SetPinned, SetSaved};
use crate::session::{Failure, Session};
use crate::store::chats::{self, Chat, ChatState};
use crate::store::messages::{self, State, Stored};
use crate::store::outbox;
use crate::store::references::{self, Pin};
use crate::store::{StoreError, account};

use super::timer::MAX_CLOCK_AHEAD_MS;

/// Pins belong to active conversations between people that this account
/// may post in now: never the own group or a chat with an agent's sponsor.
fn may_pin(chat: &Chat) -> bool {
    chat.can_post && pins_here(chat)
}

fn pins_here(chat: &Chat) -> bool {
    chat.state == ChatState::Active
        && !chat.internal
        && chat.kind != ChatKind::Agent
        && chat.group_id.is_some()
}

/// A user message as visible now: not a system line, retracted or due.
fn live(
    conn: &Connection,
    chat_id: &str,
    id: &str,
    now: u64,
) -> Result<Option<Stored>, StoreError> {
    Ok(messages::visible(conn, chat_id, id, now)?
        .filter(|row| row.message.system.is_none() && !row.message.retracted))
}

/// What this device may pin: a live message everyone in the chat can have.
fn pinnable(
    conn: &Connection,
    chat_id: &str,
    id: &str,
    now: u64,
) -> Result<Option<Stored>, StoreError> {
    Ok(live(conn, chat_id, id, now)?
        .filter(|row| matches!(row.message.state, State::Sent | State::Received)))
}

/// This device's clock in Unix milliseconds, corrected by the cell's once
/// an answer has dated it, as an own-group setting is signed; before that,
/// its `wall` clock. A sender stamps with it and every device bounds a
/// stamp by it.
fn corrected_now(session: &Session, wall: u64) -> u64 {
    match session.net.client.cell_offset() {
        Some(offset) => corrected(unix_millis(), offset),
        None => wall,
    }
}

fn corrected(local_millis: u64, offset_seconds: i64) -> u64 {
    local_millis.saturating_add_signed(offset_seconds.saturating_mul(1_000))
}

/// The stamp of a new action: the signer's clock, but always after the
/// state it replaces, which every device stored with the same stamp.
fn next_stamp(after: Option<u64>, stamped: u64) -> u64 {
    after.map_or(stamped, |at| stamped.max(at.saturating_add(1)))
}

/// Every device, the sender's included, keeps an action only when it is
/// stamped and no further ahead of its corrected clock than a timer change
/// may be.
fn in_bound(at: u64, corrected_now: u64) -> bool {
    at != 0 && at <= corrected_now.saturating_add(MAX_CLOCK_AHEAD_MS)
}

impl Core {
    /// The wall clock a pin is stamped by before the cell's time is known.
    fn pin_wall(&self) -> u64 {
        let wall = unix_millis();
        #[cfg(any(test, feature = "test-clock"))]
        let wall = wall.saturating_add(self.test_wall_ahead());
        wall
    }

    /// Saves a message on this device only, or forgets the save. Nothing is
    /// sent, synced or backed up. Unsaving always succeeds in a chat this
    /// person can open; saving needs the message to be visible now.
    pub async fn set_saved(&self, chat_id: &str, message_id: &str, saved: bool) -> SetSaved {
        self.with_session(|session| {
            if session.agent.is_some() {
                return Ok(SetSaved::NotFound);
            }
            let now = unix_millis();
            let conn = session.store.conn();
            if chats::listed_by_id(conn, chat_id, now)?.is_none() {
                return Ok(SetSaved::NotFound);
            }
            if saved && live(conn, chat_id, message_id, now)?.is_none() {
                return Ok(SetSaved::Unavailable);
            }
            session.save(|tx| {
                if saved {
                    references::save(tx, chat_id, message_id, now)
                } else {
                    references::unsave(tx, chat_id, message_id)
                }
            })?;
            Ok(SetSaved::Ok { saved })
        })
        .await
        .unwrap_or(SetSaved::Failed)
    }

    /// Pins or unpins a message for everyone in its chat. Only a person who
    /// may post there now can; an agent never can, for itself or its
    /// sponsor. A chat waiting on consent or a key change is `Held` and
    /// nothing is queued. The current state answers `Ok` without sending.
    pub async fn set_pinned(&self, chat_id: &str, message_id: &str, pinned: bool) -> SetPinned {
        let wall = self.pin_wall();
        let outcome = self
            .with_session(|session| {
                if session.agent.is_some() {
                    return Ok((SetPinned::NotAllowed, false));
                }
                let now = unix_millis();
                let Some(chat) = chats::listed_by_id(session.store.conn(), chat_id, now)? else {
                    return Ok((SetPinned::NotFound, false));
                };
                if !may_pin(&chat) {
                    return Ok((SetPinned::NotAllowed, false));
                }
                // The send gates a text waits behind refuse a pin outright.
                if !crate::handles::gate::waiting(session, &chat)?.is_empty()
                    || !crate::agents::consent_gate::waiting(session, &chat)?.is_empty()
                {
                    return Ok((SetPinned::Held, false));
                }
                if pinnable(session.store.conn(), chat_id, message_id, now)?.is_none() {
                    return Ok((SetPinned::Unavailable, false));
                }
                let me = session.identity;
                let stamped = corrected_now(session, wall);
                session.save(|tx| {
                    let current = references::shown(tx, chat_id, message_id, &me)?;
                    if current.as_ref().is_some_and(|pin| pin.pinned) == pinned {
                        return Ok((SetPinned::Ok { pinned }, false));
                    }
                    // Newer than the state this person saw.
                    let at = next_stamp(current.as_ref().map(|pin| pin.at), stamped);
                    if !in_bound(at, stamped) {
                        // Every device, this one included, would refuse it.
                        return Ok((SetPinned::Failed, false));
                    }
                    let action = Pin {
                        pinned,
                        at,
                        actor: me,
                        event: new_id(),
                    };
                    let body = Body::Pin {
                        target: message_id.to_owned(),
                        pinned,
                    };
                    let bytes = Envelope::new(action.event.clone(), at, body)
                        .to_bytes()
                        .map_err(|_| StoreError::Db)?;
                    outbox::queue_message(tx, chat_id, None, &bytes, unix_seconds())?;
                    let seq = tx.last_insert_rowid();
                    references::queue_send(tx, seq, chat_id, message_id, &action)?;
                    Ok((SetPinned::Ok { pinned }, true))
                })
            })
            .await;
        match outcome {
            Ok((outcome, queued)) => {
                if queued {
                    self.inner.wake.notify_one();
                    self.emit(Event::ReferencesChanged {
                        chat_id: chat_id.to_owned(),
                    });
                }
                outcome
            }
            Err(_) => SetPinned::Failed,
        }
    }
}

/// A member's authenticated pin or unpin. Only a person's device that may
/// post at its epoch reaches here (receive/application.rs). Its stamp is
/// kept as sent, so every device orders it alike; one stamped further ahead
/// of this clock than a timer change may be is refused. Anything invalid
/// moves the cursor and changes nothing; no message is sent again.
pub(crate) fn receive_pin(
    session: &mut Session,
    chat: &Chat,
    actor: &[u8; 32],
    seq: u64,
    envelope: Envelope,
) -> Result<Vec<Event>, Failure> {
    let bound = corrected_now(session, unix_millis());
    session.save(|tx| {
        account::set_since(tx, seq)?;
        let Body::Pin { target, pinned } = &envelope.body else {
            return Ok(Vec::new());
        };
        if !pins_here(chat)
            || !in_bound(envelope.sent_at, bound)
            || !valid_message_id(&envelope.id)
            || live(tx, &chat.id, target, unix_millis())?.is_none()
        {
            return Ok(Vec::new());
        }
        let action = Pin {
            pinned: *pinned,
            at: envelope.sent_at,
            actor: *actor,
            event: envelope.id.clone(),
        };
        if !references::apply_pin(tx, &chat.id, target, &action)? {
            return Ok(Vec::new());
        }
        Ok(vec![Event::ReferencesChanged {
            chat_id: chat.id.clone(),
        }])
    })
}

/// The pin marker on every rendering of a row: only a user message that is
/// not retracted or due and that this device shows as pinned.
pub(crate) fn mark_pinned(
    conn: &Connection,
    chat_id: &str,
    me: &[u8; 32],
    rows: &mut [Message],
    now: u64,
) -> Result<(), StoreError> {
    let pinned = references::pinned_in(conn, chat_id, me)?;
    for row in rows {
        row.pinned = row.system.is_none()
            && !row.retracted
            && row.expires_at.is_none_or(|at| at > now)
            && pinned.contains(&row.id);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
