//! Disappearing messages, enforced independently on each device
//! (ARCHITECTURE.md D10 and §8; envelopes.md E2/E4; wireframe 2.9).

use std::time::Duration;

use openmls::prelude::MlsGroup;
use rusqlite::Connection;

use crate::Core;
use crate::clock::{unix_millis, unix_seconds};
use crate::codec::new_id;
use crate::content::{Body, Envelope};
use crate::history::valid_message_id;
use crate::mls::{self, GroupState};
use crate::outcome::{ChatKind, Event, SetTimer};
use crate::session::{Failure, Session};
use crate::store::{
    StoreError, account, chats, forgotten, history::incoming, messages, outbox, search, timer,
};

const MAX_TIMER: u32 = 31_536_000;

// A change dated further ahead than this is ordered at now + this, so a fast
// clock cannot pin the chat's setting. A synced mute dated further is refused.
pub(crate) const MAX_CLOCK_AHEAD_MS: u64 = 300_000;

pub(crate) fn valid(seconds: Option<u32>) -> bool {
    seconds.is_none_or(|seconds| (1..=MAX_TIMER).contains(&seconds))
}

fn may_set(kind: ChatKind, state: Option<&GroupState>, sender: &[u8; 32]) -> bool {
    match (kind, state) {
        (ChatKind::Person, None) => true,
        (ChatKind::Person | ChatKind::Group, Some(state)) => state.may_change_settings(sender),
        _ => false,
    }
}

fn apply(
    conn: &Connection,
    chat_id: &str,
    sender: &[u8; 32],
    seconds: Option<u32>,
    at: u64,
    id: &str,
) -> Result<Option<messages::Stored>, StoreError> {
    if !timer::set(conn, chat_id, seconds, at, id)? {
        return Ok(None);
    }
    messages::system_line(
        conn,
        chat_id,
        messages::System::TimerSet {
            by: *sender,
            seconds,
        },
        at,
    )
    .map(Some)
}

/// Order a received change at its `sent_at`, but never past this device's
/// clock plus MAX_CLOCK_AHEAD_MS: a fast sender's change still applies.
fn apply_received(
    conn: &Connection,
    chat_id: &str,
    sender: &[u8; 32],
    seconds: Option<u32>,
    (sent_at, id): (u64, &str),
    now: u64,
) -> Result<Option<messages::Stored>, StoreError> {
    let at = sent_at.min(now.saturating_add(MAX_CLOCK_AHEAD_MS));
    apply(conn, chat_id, sender, seconds, at, id)
}

fn queue(
    conn: &Connection,
    chat_id: &str,
    seconds: Option<u32>,
    at: u64,
    id: String,
) -> Result<(), StoreError> {
    let wire = Envelope::new(id, at, Body::Timer { seconds })
        .to_bytes()
        .map_err(|_| StoreError::Db)?;
    outbox::queue_message(conn, chat_id, None, &wire, unix_seconds())
}

impl Core {
    pub async fn set_timer(&self, chat_id: &str, seconds: Option<u32>) -> SetTimer {
        if !valid(seconds) {
            return SetTimer::Invalid;
        }
        let result = self
            .with_session(|session| {
                if session.agent.is_some() {
                    return Ok((SetTimer::NotAllowed, None));
                }
                let conn = session.store.conn();
                let Some(chat) =
                    chats::by_id(conn, chat_id)?.filter(|chat| chat.group_id.is_some())
                else {
                    return Ok((SetTimer::NotFound, None));
                };
                if chat.state != chats::ChatState::Active {
                    return Ok((SetTimer::NotAllowed, None));
                }
                let Some(group) = session
                    .mls
                    .load_group(&chat.mls_group_id)?
                    .filter(MlsGroup::is_active)
                else {
                    return Ok((SetTimer::NotFound, None));
                };
                let me = session.identity;
                let state = mls::group_state(&group);
                if !may_set(chat.kind, state.as_ref(), &me) {
                    return Ok((SetTimer::NotAllowed, None));
                }
                if chat.timer == seconds {
                    return Ok((
                        SetTimer::Ok {
                            chat: crate::chats::summary(session, &chat)?,
                        },
                        None,
                    ));
                }
                let now = unix_millis();
                let at = timer::last_at(conn, chat_id)?
                    .map_or(now, |last| now.max(last.saturating_add(1)));
                let stamp = new_id();
                let event = session.save(|tx| {
                    let stored =
                        apply(tx, chat_id, &me, seconds, at, &stamp)?.ok_or(StoreError::Db)?;
                    queue(tx, chat_id, seconds, at, stamp)?;
                    Ok(Event::MessagesChanged {
                        chat_id: chat_id.to_owned(),
                        messages: vec![super::render_one(tx, &chat, &me, &stored)?],
                    })
                })?;
                let updated = chats::by_id(session.store.conn(), chat_id)?.ok_or(Failure::State)?;
                Ok((
                    SetTimer::Ok {
                        chat: crate::chats::summary(session, &updated)?,
                    },
                    Some(event),
                ))
            })
            .await;
        let Ok((outcome, event)) = result else {
            return SetTimer::Failed;
        };
        if let Some(event) = event {
            self.inner.wake.notify_one();
            self.emit(event);
            self.emit(Event::ChatsChanged);
        }
        outcome
    }

    /// Owned by `Core::run`; no detached sweeper survives the host's run task.
    pub(crate) async fn run_expiry(&self) {
        loop {
            let wake = self.inner.expiry_wake.notified();
            let result = self
                .with_session(|session| {
                    let now = unix_millis();
                    let deadline = next_deadline(session.store.conn())?;
                    if deadline.is_none_or(|at| at > now) {
                        return Ok((Vec::new(), deadline));
                    }
                    let events = session.store.tx(|tx| sweep(tx, now))?;
                    if !events.is_empty() {
                        let _ = search::optimize(session.store.conn());
                    }
                    Ok((events, next_deadline(session.store.conn())?))
                })
                .await;
            let wait = match result {
                Ok((events, next)) => {
                    for event in events {
                        self.emit(event);
                    }
                    next.map_or(60_000, |at| {
                        at.saturating_sub(unix_millis()).clamp(1, 60_000)
                    })
                }
                Err(_) => 60_000,
            };
            let _ = tokio::time::timeout(Duration::from_millis(wait), wake).await;
        }
    }
}

pub(crate) fn receive(
    session: &mut Session,
    chat: &chats::Chat,
    group: &MlsGroup,
    sender: &[u8; 32],
    seq: u64,
    envelope: Envelope,
) -> Result<Vec<Event>, Failure> {
    let now = unix_millis();
    let me = session.me();
    session.save(|tx| {
        account::set_since(tx, seq)?;
        let Body::Timer { seconds } = envelope.body else {
            return Ok(Vec::new());
        };
        if envelope.v != crate::content::VERSION
            || chat.state != chats::ChatState::Active
            || !valid(seconds)
            || envelope.sent_at == 0
            || !valid_message_id(&envelope.id)
            || !may_set(chat.kind, mls::group_state(group).as_ref(), sender)
        {
            return Ok(Vec::new());
        }
        let Some(stored) = apply_received(
            tx,
            &chat.id,
            sender,
            seconds,
            (envelope.sent_at, &envelope.id),
            now,
        )?
        else {
            return Ok(Vec::new());
        };
        Ok(vec![
            Event::MessagesChanged {
                chat_id: chat.id.clone(),
                messages: vec![super::render_one(tx, chat, &me, &stored)?],
            },
            Event::ChatsChanged,
        ])
    })
}

fn next_deadline(conn: &Connection) -> Result<Option<u64>, StoreError> {
    Ok(timer::next(conn)?
        .into_iter()
        .chain(incoming::next_expiry(conn)?)
        .min())
}

/// Queue after the creating Welcome so the first text observes the same default.
pub(crate) fn apply_default(
    conn: &Connection,
    chat_id: &str,
    sender: &[u8; 32],
) -> Result<Option<messages::Stored>, StoreError> {
    let Some(seconds) = super::privacy::new_chat_timer(conn)? else {
        return Ok(None);
    };
    let at = unix_millis();
    let stamp = new_id();
    let line = apply(conn, chat_id, sender, Some(seconds), at, &stamp)?;
    if line.is_some() {
        queue(conn, chat_id, Some(seconds), at, stamp)?;
    }
    Ok(line)
}

/// Expire before painting a late-arriving message. The caller holds its
/// mailbox transaction, so the tombstone survives the same ACK.
pub(crate) fn expire_row(
    conn: &Connection,
    chat_id: &str,
    row: &messages::Stored,
) -> Result<bool, StoreError> {
    if row.message.expires_at.is_none_or(|at| at > unix_millis()) {
        return Ok(false);
    }
    forgotten::forget(
        conn,
        chat_id,
        std::slice::from_ref(&row.message.id),
        unix_seconds(),
    )?;
    Ok(true)
}

pub(crate) fn sweep_on_open(conn: &Connection, now: u64) -> Result<bool, StoreError> {
    incoming::expire_staged(conn, now)?;
    let mut deleted = false;
    loop {
        let due = timer::due(conn, now)?;
        if due.is_empty() {
            return Ok(deleted);
        }
        for (chat_id, message_ids) in due {
            deleted |= !forgotten::forget(conn, &chat_id, &message_ids, now / 1_000)?.is_empty();
        }
    }
}

pub(crate) fn sweep(conn: &Connection, now: u64) -> Result<Vec<Event>, StoreError> {
    incoming::expire_staged(conn, now)?;
    let mut events = Vec::new();
    for (chat_id, message_ids) in timer::due(conn, now)? {
        let message_ids = forgotten::forget(conn, &chat_id, &message_ids, now / 1_000)?;
        if !message_ids.is_empty() {
            events.push(Event::MessagesRemoved {
                chat_id,
                message_ids,
            });
        }
    }
    if !events.is_empty() {
        events.push(Event::ChatsChanged);
    }
    Ok(events)
}

#[cfg(test)]
mod tests;
