//! Accept a replacement only from the enrolled host's authenticated
//! sponsor room (ARCHITECTURE.md §6; docs/guidelines/envelopes.md E4; agents.md A3–A5).

use openmls::prelude::MlsGroup;

use crate::agent_card::{self, MAX_CARD};
use crate::clock::unix_seconds;
use crate::codec::{b64url, unb64url};
use crate::credential::{self, Kind};
use crate::mls::{self, Change, group_state};
use crate::outcome::ChatKind;
use crate::session::{AgentSelf, Failure, Session};
use crate::store::{
    StoreError, account, agent_self,
    chats::{self, Chat},
    outbox,
};
use crate::sync::commit::CommitIntent;

pub(crate) struct Renewal<'a> {
    pub sender: &'a [u8; 32],
    pub subject: &'a [u8; 32],
    pub seq: u64,
    pub credential: String,
    pub card: String,
}

pub(crate) fn receive(
    session: &mut Session,
    chat: &Chat,
    group: &MlsGroup,
    renewal: Renewal<'_>,
) -> Result<bool, Failure> {
    let pass = |session: &mut Session| {
        session.save(|tx| account::set_since(tx, renewal.seq))?;
        Ok(false)
    };
    let Some(host) = session.agent.as_ref() else {
        return pass(session);
    };
    if renewal.sender != &host.sponsor
        || chat.kind != ChatKind::Agent
        || chat.peer_identity.as_deref() != Some(host.sponsor.as_slice())
        || !is_sponsor_room(group, host, Some(renewal.subject))?
        || renewal.credential.len() != (credential::LEN * 4).div_ceil(3)
        || renewal.card.len() > (MAX_CARD * 4).div_ceil(3)
    {
        return pass(session);
    }
    let Some((credential, card_bytes)) = unb64url(&renewal.credential).zip(unb64url(&renewal.card))
    else {
        return pass(session);
    };
    let conn = session.store.conn();
    let previous = agent_self::get(conn)?.ok_or(Failure::Store)?;
    if previous.id != host.id {
        return Err(Failure::State);
    }
    if session
        .mls
        .check_agent_renewal(&credential, &card_bytes, &previous.card)
        .is_err()
    {
        return pass(session);
    }
    let card = agent_card::verify(&card_bytes).map_err(|_| Failure::Policy)?;
    let at = unix_seconds();
    let groups = chats::active_group_chats(conn)?;
    if !session.save(|tx| {
        account::set_since(tx, renewal.seq)?;
        if !agent_self::renew(tx, &previous.id, &credential, &card_bytes, card.expires_at)? {
            return Ok(false);
        }
        for chat_id in groups {
            if !outbox::has_pending_self_update(tx, &chat_id)? {
                outbox::queue_intent(tx, &chat_id, &CommitIntent::Update, at)?;
            }
        }
        Ok(true)
    })? {
        return Ok(false);
    }
    // All fallible validation and writes completed. The next send or refill
    // sees the exact same replacement as a reload of this encrypted store.
    session.mls.install_agent_credential(credential);
    session.agent.as_mut().ok_or(Failure::State)?.card = card;
    Ok(true)
}

/// Recognize the one immutable room that can carry sponsor control.
pub(crate) fn is_sponsor_room(
    group: &MlsGroup,
    host: &AgentSelf,
    subject: Option<&[u8; 32]>,
) -> Result<bool, Failure> {
    if !group.is_active()
        || group_state(group)
            .is_none_or(|state| state.agent_chat.as_deref() != Some(b64url(&host.key).as_str()))
    {
        return Ok(false);
    }
    let (mut sponsor, mut agent) = (false, false);
    for member in mls::members(group) {
        let (_, leaf) = member?;
        match leaf.kind {
            Kind::Device if leaf.identity == host.sponsor => {
                sponsor |= subject.is_none_or(|required| &leaf.subject_key == required)
            }
            Kind::Agent if leaf.identity == host.sponsor && leaf.subject_key == host.key => {
                agent = true
            }
            _ => return Ok(false),
        }
    }
    Ok(sponsor && agent)
}

pub(crate) fn change(session: &Session, group: &MlsGroup) -> Result<Option<Change>, Failure> {
    if session.agent.is_none() {
        return Ok(Some(Change::default()));
    }
    let current = agent_self::get(session.store.conn())?.ok_or(StoreError::Db)?;
    Ok(session.mls.agent_renewal_change(group, &current.card)?)
}
