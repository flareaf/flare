//! The agent host's record of the engagements it asked for, as it learns
//! each step: the sponsor's answer, the seat taken or ended, the person's
//! Done and the close (docs/guidelines/agents.md A8–A10; ARCHITECTURE.md
//! §6). Each state is recorded once, and `joined` always before what
//! follows it: it waits for the person's name, unless a later step is due
//! first. The name is the person's own text: the CLI wraps it.

use rusqlite::Connection;

use crate::agents::host::HostEngagementState as State;
use crate::clock::unix_millis;
use crate::store::StoreError;
use crate::store::agent_activity::visible_chat_id;
use crate::store::chats::Chat;
use crate::store::engagements::{self, Ended, Role, Room};
use crate::store::host_engagements::{self as events, New};
use crate::store::members;
use crate::text::clean_name;

/// The sponsor built the room `mls_id` for the request and sent its link.
pub(crate) fn ready(
    tx: &Connection,
    request_id: &str,
    mls_id: &[u8],
    link: &str,
) -> Result<bool, StoreError> {
    let chat_id = visible_chat_id(tx, mls_id)?;
    events::record(
        tx,
        &New {
            link: Some(link),
            ..step(request_id, State::Ready, Some(mls_id), chat_id.as_deref())
        },
    )
}

/// The sponsor declined the request.
pub(crate) fn refused(tx: &Connection, request_id: &str) -> Result<bool, StoreError> {
    events::record(tx, &step(request_id, State::Refused, None, None))
}

/// The seat was taken: recorded once the person is named, or with `force`
/// unnamed, because a later step is due.
pub(crate) fn joined(tx: &Connection, chat: &Chat, force: bool) -> Result<bool, StoreError> {
    let Some((request_id, room)) = own(tx, &chat.mls_group_id)? else {
        return Ok(false);
    };
    let Some(joiner) = room.joiner else {
        return Ok(false);
    };
    if events::reached(tx, &request_id, State::Joined)? {
        return Ok(false);
    }
    let name = name(tx, chat, &joiner)?;
    if name.is_none() && !force {
        return Ok(false);
    }
    events::record(
        tx,
        &New {
            by: name.as_deref(),
            ..step(
                &request_id,
                State::Joined,
                Some(&chat.mls_group_id),
                Some(&chat.id),
            )
        },
    )
}

/// The cell ended the invite before anyone took the seat.
pub(crate) fn ended(
    tx: &Connection,
    room: &Room,
    chat: &Chat,
    ended: Ended,
) -> Result<bool, StoreError> {
    let Some(request_id) = room
        .request_id
        .as_deref()
        .filter(|_| room.role == Role::Agent)
    else {
        return Ok(false);
    };
    let state = match ended {
        Ended::Declined => State::Declined,
        Ended::Expired => State::Expired,
    };
    events::record(
        tx,
        &step(request_id, state, Some(&chat.mls_group_id), Some(&chat.id)),
    )
}

/// The person who took the seat is done.
pub(crate) fn done(tx: &Connection, chat: &Chat) -> Result<bool, StoreError> {
    let Some((request_id, room)) = own(tx, &chat.mls_group_id)? else {
        return Ok(false);
    };
    joined(tx, chat, true)?;
    let name = match room.joiner {
        Some(joiner) => name(tx, chat, &joiner)?,
        None => None,
    };
    events::record(
        tx,
        &New {
            by: name.as_deref(),
            ..step(
                &request_id,
                State::Done,
                Some(&chat.mls_group_id),
                Some(&chat.id),
            )
        },
    )
}

/// The room closed, which removed this host from it.
pub(crate) fn closed(tx: &Connection, chat: &Chat) -> Result<bool, StoreError> {
    let Some((request_id, _)) = own(tx, &chat.mls_group_id)? else {
        return Ok(false);
    };
    joined(tx, chat, true)?;
    engagements::set_closed(tx, &chat.mls_group_id)?;
    events::record(
        tx,
        &step(
            &request_id,
            State::Closed,
            Some(&chat.mls_group_id),
            Some(&chat.id),
        ),
    )
}

/// The room's engagement, when this host asked for it.
fn own(tx: &Connection, mls_id: &[u8]) -> Result<Option<(String, Room)>, StoreError> {
    Ok(engagements::room_row(tx, mls_id)?
        .filter(|room| room.role == Role::Agent)
        .and_then(|room| Some((room.request_id.clone()?, room))))
}

fn name(tx: &Connection, chat: &Chat, who: &[u8; 32]) -> Result<Option<String>, StoreError> {
    Ok(members::name(tx, &chat.id, who)?.and_then(|name| clean_name(&name)))
}

fn step<'a>(
    request_id: &'a str,
    state: State,
    mls_id: Option<&'a [u8]>,
    chat_id: Option<&'a str>,
) -> New<'a> {
    New {
        request_id,
        state,
        mls_id,
        chat_id,
        link: None,
        by: None,
        at: unix_millis(),
    }
}
