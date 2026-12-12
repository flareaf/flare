//! Closing an engagement room: one commit that sets `closed` and removes
//! every agent leaf (docs/guidelines/agents.md A4, A10). A sponsor's device
//! may close at any time; any person once both sides are done or the
//! grant has ended; every member checks the same (mls::check_lifecycle).
//! Two devices that close at once race at the cell: the loser rebuilds
//! against a closed room, which needs no commit, and is dropped.

use openmls::prelude::MlsGroup;
use rusqlite::Connection;

use super::{CloseEngagement, both_done, verify_grant};
use crate::clock::unix_seconds;
use crate::codec::{b64url, unb64url};
use crate::credential::Kind;
use crate::engine::Core;
use crate::mls::{self, Change, group_state};
use crate::session::{Failure, Session};
use crate::store::agent_activity::visible_chat_id;
use crate::store::chats::{self, ChatState};
use crate::store::engagements::Stage;
use crate::store::{StoreError, engagements, outbox};
use crate::sync::commit::{CommitIntent, queue};

impl Core {
    /// Closes the engagement room `chat_id` (A10). A still-open invite is
    /// withdrawn at the end of the outbox turn that sends the close.
    pub async fn close_engagement(&self, chat_id: &str) -> CloseEngagement {
        match self.with_session(|session| request(session, chat_id)).await {
            Ok(CloseEngagement::Queued) => {
                self.inner.wake.notify_one();
                CloseEngagement::Queued
            }
            Ok(outcome) => outcome,
            Err(_) => CloseEngagement::Failed,
        }
    }
}

fn request(session: &mut Session, chat_id: &str) -> Result<CloseEngagement, Failure> {
    if session.agent.is_some() {
        return Ok(CloseEngagement::NotAllowed);
    }
    let conn = session.store.conn();
    let Some(chat) = chats::by_id(conn, chat_id)?
        .filter(|chat| chat.state == ChatState::Active && chat.group_id.is_some())
    else {
        return Ok(CloseEngagement::NotFound);
    };
    let Some(engagement) = session
        .mls
        .load_group(&chat.mls_group_id)?
        .and_then(|group| group_state(&group))
        .and_then(|state| state.engagement)
    else {
        return Ok(CloseEngagement::NotFound);
    };
    if engagement.closed {
        return Ok(CloseEngagement::Queued);
    }
    let (grant, sponsor) = unb64url(&engagement.grant)
        .and_then(|wire| verify_grant(&wire).ok())
        .ok_or(Failure::Policy)?;
    if sponsor != session.identity
        && !both_done(conn, &chat.mls_group_id)?
        && unix_seconds() < grant.closes_at
    {
        return Ok(CloseEngagement::NotAllowed);
    }
    if !engagements::close_queued(conn, &chat.id, false)? {
        queue(session, &chat, &CommitIntent::CloseEngagement)?;
    }
    Ok(CloseEngagement::Queued)
}

/// The close commit's change, or `None` when the room is closed already
/// or is no engagement's: nothing to commit.
pub(crate) fn close_change(group: &MlsGroup) -> Result<Option<Change>, Failure> {
    let Some(mut state) = group_state(group) else {
        return Ok(None);
    };
    let Some(engagement) = state
        .engagement
        .as_mut()
        .filter(|engagement| !engagement.closed)
    else {
        return Ok(None);
    };
    engagement.closed = true;
    let mut removes = Vec::new();
    for member in mls::members(group) {
        let (index, leaf) = member?;
        if leaf.kind == Kind::Agent {
            removes.push(index);
            let key = b64url(&leaf.subject_key);
            state.posting_agents.retain(|agent| *agent != key);
        }
    }
    Ok(Some(Change {
        removes,
        state: Some(state),
        ..Change::default()
    }))
}

/// Queues the close behind whatever the chat has waiting, once: `false`
/// when a close is already queued (or failed, which a person may retry).
pub(crate) fn queue_close(tx: &Connection, chat_id: &str) -> Result<bool, StoreError> {
    if engagements::close_queued(tx, chat_id, true)? {
        return Ok(false);
    }
    outbox::queue_intent(tx, chat_id, &CommitIntent::CloseEngagement, unix_seconds())?;
    Ok(true)
}

/// Two of the sponsor's devices confirmed one request and built two rooms:
/// every room for it but the one whose id sorts lowest is closed, by the
/// device that hears of the other; its seat is withdrawn at the turn's end.
pub(crate) fn close_duplicates(tx: &Connection, request_id: &str) -> Result<bool, StoreError> {
    let rooms = engagements::by_request(tx, request_id)?;
    let Some(lowest) = rooms.iter().map(|room| room.mls_id.clone()).min() else {
        return Ok(false);
    };
    let mut queued = false;
    for room in rooms {
        if room.mls_id == lowest || room.stage == Stage::Closed {
            continue;
        }
        let chat_id = match room.room_chat_id {
            Some(chat_id) => Some(chat_id),
            None => visible_chat_id(tx, &room.mls_id)?,
        };
        if let Some(chat_id) = chat_id {
            queued |= queue_close(tx, &chat_id)?;
        }
    }
    Ok(queued)
}
