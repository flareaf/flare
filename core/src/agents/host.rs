//! The agent host's capability boundary; no tool can widen its signed
//! scope (ARCHITECTURE.md §6; docs/guidelines/agents.md A1, A4, A8; envelopes.md E4).

pub(crate) mod app;
mod engagement;
mod extract;
mod files;
pub(crate) mod hold;
mod read;
mod send;
mod text;

mod transport;
pub use super::host_outcome::*;
pub use crate::media::fetch::{HostSealed, HostStamp};
pub use engagement::HostEngagementAsk;
pub use extract::MAX_EXTRACT_BYTES;
pub use send::HostDocumentSend;
pub use text::{
    HostAttachmentText, HostText, HostTextState, HostUnreadable, HostWindow, HostWindowError,
};
pub(crate) use transport::authenticated_stream;

use openmls::prelude::MlsGroup;

use super::scope::{Admit, admits};
use crate::agent_account::renewal::is_sponsor_room;
use crate::agent_card::{self, AgentCard, Role};
use crate::clock::unix_seconds;
use crate::credential::Kind;
use crate::engine::Core;
use crate::mls;
use crate::session::{AgentSelf, Session};
use crate::store::chats::{self, Chat};

pub fn host_timestamp(ms: u64) -> Option<String> {
    super::wire::utc_timestamp(ms / 1_000)
}

impl Core {
    /// Installation check only; this conveys no permission to read cached data.
    pub async fn host_identity(&self) -> bool {
        self.with_session(|session| Ok(session.agent.is_some()))
            .await
            .unwrap_or(false)
    }

    pub async fn host_preflight(&self) -> HostRead<()> {
        self.with_session(|session| Ok(authenticated(session).map(|_| ())))
            .await
            .unwrap_or(Err(HostError::Unavailable))
    }
}

pub(super) fn authenticated(session: &Session) -> HostRead<&AgentSelf> {
    let host = session.agent.as_ref().ok_or(HostError::NotAllowed)?;
    if session.net.access_lost() {
        return Err(HostError::Ended(HostEnded::Revoked));
    }
    if host.card.expires_at <= unix_seconds() {
        return Err(HostError::Ended(HostEnded::Expired));
    }
    if !session.net.agent_online() {
        return Err(HostError::Unavailable);
    }
    Ok(host)
}

pub(crate) fn authorize(session: &Session, role: Role) -> HostRead<&AgentSelf> {
    let host = authenticated(session)?;
    if !host.card.allows(role) {
        return Err(HostError::NotAllowed);
    }
    Ok(host)
}

pub(crate) fn authorized_chat(session: &Session, id: &str, host: &AgentSelf) -> HostRead<Chat> {
    chats::by_id(session.store.conn(), id)
        .map_err(|_| HostError::Unavailable)?
        .filter(|chat| host.can_list(chat))
        .ok_or(HostError::NoSuchChat)
}

/// Check the card actually installed in this MLS epoch, not just the latest
/// grant stored by the host. The member's issuer and scope cannot be relabelled.
pub(crate) fn room_card(session: &Session, chat: &Chat, host: &AgentSelf) -> HostRead<AgentCard> {
    let group = session
        .mls
        .load_group(&chat.mls_group_id)
        .map_err(|_| HostError::Unavailable)?
        .filter(|group| group.is_active())
        .ok_or(HostError::NoSuchChat)?;
    room_card_in_group(&group, host)
}

pub(crate) fn room_card_in_group(group: &MlsGroup, host: &AgentSelf) -> HostRead<AgentCard> {
    if !group.is_active() {
        return Err(HostError::NoSuchChat);
    }
    let own = group.own_leaf_node().ok_or(HostError::NoSuchChat)?;
    let leaf = mls::admitted_leaf(own.credential(), own.signature_key().as_slice())
        .map_err(|_| HostError::Unavailable)?;
    if leaf.kind != Kind::Agent || leaf.subject_key != host.key || leaf.identity != host.sponsor {
        return Err(HostError::NotAllowed);
    }
    let bytes = mls::card_bytes(group.extensions(), &host.key)
        .map_err(|_| HostError::Unavailable)?
        .ok_or(HostError::NotAllowed)?;
    let mut card = agent_card::verify(bytes).map_err(|_| HostError::NotAllowed)?;
    if card.expires_at <= unix_seconds()
        || leaf.not_after != Some(card.expires_at)
        || card.agent_key().as_ref() != Ok(&host.key)
        || card.sponsor_key().as_ref() != Ok(&host.sponsor)
    {
        return Err(HostError::NotAllowed);
    }
    let state = mls::group_state(group);
    if state
        .as_ref()
        .is_some_and(|state| state.agent_chat.is_some())
    {
        if !is_sponsor_room(group, host, None).map_err(|_| HostError::Unavailable)? {
            return Err(HostError::NotAllowed);
        }
        return Ok(card);
    }
    match admits(&card, state.as_ref(), group.group_id().as_slice()) {
        Admit::Card => Ok(card),
        // A8: in an engagement room the tools have the grant's roles only.
        Admit::Grant(grant) => {
            card.roles.retain(|role| grant.roles.contains(role));
            Ok(card)
        }
        Admit::No => Err(HostError::NotAllowed),
    }
}
