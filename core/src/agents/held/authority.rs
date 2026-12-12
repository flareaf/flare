//! Bind sponsor controls to the immutable private MLS room and an exact
//! signed agent card (ARCHITECTURE.md §6; docs/guidelines/envelopes.md E4;
//! docs/guidelines/agents.md A8).

use openmls::prelude::MlsGroup;
use rusqlite::Connection;

use crate::agent_card::{self, AgentCard};
use crate::agents::scope::{Admit, admits_remembered};
use crate::clock::unix_seconds;
use crate::codec::{b64url, unb64url};
use crate::credential::Kind;
use crate::mls::{self, AgentPolicy, Leaf, group_state};
use crate::outcome::ChatKind;
use crate::session::{Failure, Session};
use crate::store::agents::{self, State, StoredAgent};
use crate::store::chats::{self, Chat, ChatState};
use crate::store::{StoreError, agent_activity, engagements};

/// The author's subject key must be checked by the caller; this proves which
/// agent and sponsor belong to the local room and current MLS epoch.
pub(crate) fn own_agent(
    conn: &Connection,
    chat: &Chat,
    group: &MlsGroup,
    me: &[u8; 32],
) -> Result<Option<(StoredAgent, AgentCard)>, StoreError> {
    if !visible(chat)
        || chat.kind != ChatKind::Agent
        || !chat.can_post
        || !group.is_active()
        || group.group_id().as_slice() != chat.mls_group_id.as_slice()
    {
        return Ok(None);
    }
    let Some(key): Option<&[u8; 32]> = chat
        .peer_identity
        .as_deref()
        .and_then(|key| key.try_into().ok())
    else {
        return Ok(None);
    };
    if !group_state(group).is_some_and(|state| {
        state.agents == AgentPolicy::Allow
            && state.agent_chat.as_deref() == Some(b64url(key).as_str())
    }) {
        return Ok(None);
    }
    let now = unix_seconds();
    let Some(leaf) =
        member(group, key).filter(|leaf| leaf.kind == Kind::Agent && &leaf.identity == me)
    else {
        return Ok(None);
    };
    let Some(card) = mls::card_bytes(group.extensions(), key)
        .ok()
        .flatten()
        .and_then(|bytes| agent_card::verify(bytes).ok())
        .filter(|card| {
            card.agent_key().as_ref() == Ok(key)
                && card.sponsor_key().as_ref() == Ok(me)
                && now < card.expires_at
                && leaf.not_after.is_some_and(|end| card.expires_at <= end)
        })
    else {
        return Ok(None);
    };
    Ok(agents::by_key(conn, key)?
        .filter(|agent| {
            agent.state == State::Active
                && agent.expires_at > now
                && agent.chat_id.as_deref() == Some(chat.id.as_str())
        })
        .map(|agent| (agent, card)))
}

pub(super) fn member(group: &MlsGroup, key: &[u8; 32]) -> Option<Leaf> {
    let member = group
        .members()
        .find(|member| member.signature_key.as_slice() == key.as_slice())?;
    mls::admitted_leaf(&member.credential, &member.signature_key).ok()
}

pub(super) fn load_room(
    session: &Session,
    room: &str,
) -> Result<Option<(Chat, StoredAgent, AgentCard)>, Failure> {
    let conn = session.store.conn();
    let Some(chat) = chats::by_id(conn, room)? else {
        return Ok(None);
    };
    let Some(group) = session.mls.load_group(&chat.mls_group_id)? else {
        return Ok(None);
    };
    Ok(own_agent(conn, &chat, &group, &session.identity)?.map(|(agent, card)| (chat, agent, card)))
}

fn visible(chat: &Chat) -> bool {
    !chat.internal && chat.state == ChatState::Active && chat.group_id.is_some()
}

/// A room the card names, or one whose grant admits the agent (A8).
fn scoped(conn: &Connection, card: &AgentCard, group: &[u8]) -> Result<bool, StoreError> {
    let room = engagements::room(conn, group)?;
    Ok(admits_remembered(card, room.as_ref(), group) != Admit::No)
}

/// The own 1:1 is allowed only for settings, not holds: the host never holds
/// sends there. A normal room need not have the agent yet to receive settings.
pub(super) fn wire_target(
    conn: &Connection,
    card: &AgentCard,
    own: Option<&Chat>,
    conversation: &str,
) -> Result<Option<String>, StoreError> {
    if let Some(chat) = own.filter(|chat| b64url(&chat.mls_group_id) == conversation) {
        return Ok(Some(chat.id.clone()));
    }
    let Some(group) = unb64url(conversation) else {
        return Ok(None);
    };
    if !scoped(conn, card, &group)? {
        return Ok(None);
    }
    agent_activity::visible_chat_id(conn, &group)
}

pub(super) fn local_target(
    conn: &Connection,
    card: &AgentCard,
    own: Option<&Chat>,
    id: &str,
) -> Result<Option<String>, StoreError> {
    let Some(chat) = chats::by_id(conn, id)?.filter(visible) else {
        return Ok(None);
    };
    let conversation = b64url(&chat.mls_group_id);
    let allowed = if chat.kind == ChatKind::Agent {
        own.is_some_and(|own| own.id == chat.id)
    } else {
        scoped(conn, card, &chat.mls_group_id)?
    };
    Ok(allowed.then_some(conversation))
}
