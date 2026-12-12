//! Done from either side, and when an engagement room closes
//! (docs/guidelines/agents.md A8, A10; docs/guidelines/envelopes.md E1).
//! A Done is a control message in the room; every member records whose
//! side it was from, the sponsor's side being the sponsor's devices and the
//! agent its grant admits. A person's device that sees both sides done
//! closes the room; so does a sponsor's device past the room's time or once
//! the cell ended the invite unjoined, and the person who joined once the
//! grant has ended. Checked at the end of each outbox turn, so a close that
//! comes due while the device sleeps happens on its next turn.

use openmls::prelude::MlsGroup;
use rusqlite::Connection;

use super::outcome::{EngagementDone, EngagementRole, EngagementSide, EngagementStage};
use super::{EngagementSummary, verify_grant};
use crate::clock::{unix_millis, unix_seconds};
use crate::codec::{new_id, unb64url};
use crate::content::{Body, Envelope};
use crate::credential::Kind;
use crate::engine::Core;
use crate::mls::group_state;
use crate::net::engagements as cell;
use crate::outcome::{Composer, Event};
use crate::receive::Effects;
use crate::session::{Failure, Net, Session};
use crate::store::agent_activity::visible_chat_id;
use crate::store::chats::{self, Chat, ChatState};
use crate::store::engagements::{self, Role, Room, Stage};
use crate::store::{StoreError, account, outbox};

impl Core {
    /// Marks this person's side of the engagement in `chat_id` done (A10).
    pub async fn engagement_done(&self, chat_id: &str) -> EngagementDone {
        let sent = self
            .with_session(|session| {
                if session.agent.is_some() {
                    return Ok((EngagementDone::NotFound, false));
                }
                super::send_done(session, chat_id)
            })
            .await;
        match sent {
            Ok((outcome, queued)) => {
                if queued {
                    self.emit(Event::ChatsChanged);
                    self.emit(Event::EngagementsChanged);
                    self.inner.wake.notify_one();
                }
                outcome
            }
            Err(_) => EngagementDone::Failed,
        }
    }
}

/// Queues this device's Done in the room and records its side, the
/// person's or the host's alike; `true` when something was queued. A side
/// already done is not sent again.
pub(crate) fn send_done(
    session: &mut Session,
    chat_id: &str,
) -> Result<(EngagementDone, bool), Failure> {
    let conn = session.store.conn();
    let Some(chat) = chats::by_id(conn, chat_id)?
        .filter(|chat| chat.state == ChatState::Active && chat.group_id.is_some())
    else {
        return Ok((EngagementDone::NotFound, false));
    };
    let Some(room) = engagements::room_row(conn, &chat.mls_group_id)? else {
        return Ok((EngagementDone::NotFound, false));
    };
    if room.stage == Stage::Closed || closed_in(conn, &chat)? {
        return Ok((EngagementDone::Closed, false));
    }
    let side = match room.role {
        Role::Client => EngagementSide::Client,
        Role::Sponsor | Role::Agent => EngagementSide::Sponsor,
    };
    if room.done_by.contains(&side) {
        return Ok((EngagementDone::Sent, false));
    }
    let person = session.agent.is_none();
    let wire = Envelope::new(new_id(), unix_millis(), Body::EngagementDone {});
    session.save(|tx| {
        engagements::mark_done(tx, &room.mls_id, side)?;
        outbox::queue_control(tx, &chat.id, &wire, unix_seconds())?;
        if person && both_done(tx, &room.mls_id)? {
            super::queue_close(tx, &chat.id)?;
        }
        Ok(())
    })?;
    Ok((EngagementDone::Sent, true))
}

/// A Done another member sent: its side, by who sent it, is recorded; a
/// person's device that now holds both sides closes the room.
pub(crate) fn done_received(
    session: &mut Session,
    chat: &Chat,
    group: &MlsGroup,
    (subject, kind, sender): ([u8; 32], Kind, [u8; 32]),
    seq: u64,
    effects: &mut Effects,
) -> Result<Vec<Event>, Failure> {
    let grant = group_state(group)
        .and_then(|state| state.engagement)
        .filter(|engagement| !engagement.closed)
        .and_then(|engagement| verify_grant(&unb64url(&engagement.grant)?).ok());
    let side = grant.and_then(|(grant, sponsor)| match kind {
        Kind::Agent => grant
            .agent_key()
            .is_ok_and(|agent| agent == subject)
            .then_some(EngagementSide::Sponsor),
        Kind::Device if sender == sponsor => Some(EngagementSide::Sponsor),
        Kind::Device => Some(EngagementSide::Client),
    });
    let person = session.agent.is_none();
    session.save(|tx| {
        account::set_since(tx, seq)?;
        let Some(side) = side else {
            return Ok(Vec::new());
        };
        if !engagements::mark_done(tx, &chat.mls_group_id, side)? {
            return Ok(Vec::new());
        }
        if person && both_done(tx, &chat.mls_group_id)? {
            effects.queued |= super::queue_close(tx, &chat.id)?;
        }
        if !person && side == EngagementSide::Client {
            super::host_events::done(tx, chat)?;
        }
        Ok(vec![Event::ChatsChanged, Event::EngagementsChanged])
    })
}

/// Both sides of the engagement in the room `mls_id` are done, as this
/// device has heard.
pub(crate) fn both_done(conn: &Connection, mls_id: &[u8]) -> Result<bool, StoreError> {
    Ok(engagements::room_row(conn, mls_id)?.is_some_and(|room| room.both_done()))
}

/// The engagement room is closed, as its group says or this device decided.
pub(crate) fn closed_in(conn: &Connection, chat: &Chat) -> Result<bool, StoreError> {
    if engagements::room(conn, &chat.mls_group_id)?.is_some_and(|room| room.closed) {
        return Ok(true);
    }
    Ok(engagements::room_row(conn, &chat.mls_group_id)?
        .is_some_and(|room| room.stage == Stage::Closed))
}

/// The engagement summary of a chat, and its composer closed when the
/// room is (A10). `None` for any other chat.
pub(crate) fn summary(
    conn: &Connection,
    chat: &Chat,
    composer: &mut Composer,
) -> Result<Option<EngagementSummary>, StoreError> {
    let Some(room) = engagements::room_row(conn, &chat.mls_group_id)? else {
        return Ok(None);
    };
    let state = if closed_in(conn, chat)? {
        if !matches!(composer, Composer::Removed) {
            *composer = Composer::Closed;
        }
        EngagementStage::Closed
    } else if room.stage == Stage::Joined || room.joiner.is_some() {
        EngagementStage::Joined
    } else {
        EngagementStage::Open
    };
    Ok(Some(EngagementSummary {
        role: match room.role {
            Role::Sponsor => EngagementRole::Sponsor,
            Role::Client => EngagementRole::Client,
            Role::Agent => EngagementRole::Agent,
        },
        state,
        done_by: room.done_by,
        closes_at: room.closes_at,
    }))
}

impl Core {
    /// Closes the rooms that are due and withdraws the seats of closed
    /// ones; `true` when it queued a close.
    pub(super) async fn settle_engagements(&self, net: &Net) -> Result<bool, Failure> {
        let (queued, withdraw) = self
            .with_session(|session| {
                let due = due(session)?;
                let queued = session.store.tx(|tx| {
                    let mut queued = false;
                    for chat_id in &due.close {
                        queued |= super::queue_close(tx, chat_id)?;
                    }
                    Ok(queued)
                })?;
                Ok((queued, due.withdraw))
            })
            .await?;
        for room in withdraw {
            cell::withdraw(net, &room.selector).await?;
            self.with_session(|session| {
                Ok(session
                    .store
                    .tx(|tx| engagements::seat_gone(tx, &room.mls_id))?)
            })
            .await?;
        }
        Ok(queued)
    }
}

/// What the end of an outbox turn owes the person's engagements: rooms to
/// close now, and the sponsor's seats to withdraw from closed rooms.
struct Due {
    close: Vec<String>,
    withdraw: Vec<Room>,
}

fn due(session: &Session) -> Result<Due, Failure> {
    let mut due = Due {
        close: Vec::new(),
        withdraw: Vec::new(),
    };
    if session.agent.is_some() {
        return Ok(due);
    }
    let conn = session.store.conn();
    let now = unix_seconds();
    for room in engagements::unsettled(conn)? {
        let chat_id = match room.room_chat_id.clone() {
            Some(chat_id) => Some(chat_id),
            None => visible_chat_id(conn, &room.mls_id)?,
        };
        let chat = chat_id
            .map(|id| chats::by_id(conn, &id))
            .transpose()?
            .flatten();
        let closed = match &chat {
            Some(chat) => closed_in(conn, chat)?,
            None => room.stage == Stage::Closed,
        };
        if closed {
            if room.role == Role::Sponsor && room.seat_open {
                due.withdraw.push(room);
            }
            continue;
        }
        let Some(chat) = chat.filter(|chat| chat.state == ChatState::Active) else {
            continue;
        };
        let time_up = room.closes_at != 0 && now >= room.closes_at;
        let close = match room.role {
            Role::Sponsor => room.ended.is_some() || time_up || room.both_done(),
            Role::Client => time_up || room.both_done(),
            Role::Agent => false,
        };
        if close && !engagements::close_queued(conn, &chat.id, true)? {
            due.close.push(chat.id);
        }
    }
    Ok(due)
}
