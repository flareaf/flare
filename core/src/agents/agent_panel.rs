//! Agent disclosures and their vote status as presentation data only
//! (ARCHITECTURE.md §6; docs/guidelines/app.md F2; wireframes 4.7–4.9).

use std::collections::BTreeSet;

use rusqlite::Connection;

use super::outcome::{AgentBadge, AiLine, ChatAgent, ChatAgents, Consent};
use super::{policy, vote_intent};
use crate::agent_card::{self, AgentCard};
use crate::clock::unix_seconds;
use crate::credential::Kind;
use crate::engine::Core;
use crate::member_id;
use crate::mls::{self, group_state};
use crate::outcome::ChatKind;
use crate::session::{Failure, Session};
use crate::store::{
    StoreError, agent_activity, agent_cards, agent_status, agent_votes, agents, chats,
    chats::Chat,
    members::{self, Member},
    messages,
};

impl Core {
    pub async fn chat_agents(&self, id: &str) -> ChatAgents {
        self.with_session(|session| collect(session, id))
            .await
            .unwrap_or(ChatAgents::Failed)
    }
}

fn collect(session: &Session, id: &str) -> Result<ChatAgents, Failure> {
    let conn = session.store.conn();
    let Some(chat) = chats::by_id(conn, id)?.filter(|chat| chat.group_id.is_some()) else {
        return Ok(ChatAgents::NoSuchChat);
    };
    let Some(group) = session
        .mls
        .load_group(&chat.mls_group_id)?
        .filter(|group| group.is_active())
    else {
        return Ok(ChatAgents::NoSuchChat);
    };
    let state = group_state(&group);
    let own = group.own_leaf_node().ok_or(Failure::Mls)?;
    let actor = mls::admitted_leaf(own.credential(), own.signature_key().as_slice())?;
    let people = vote_intent::people(&group, state.as_ref())?;
    let mut rows = Vec::new();
    let mut present = BTreeSet::new();
    for leaf in mls::members(&group) {
        let (_, leaf) = leaf?;
        if leaf.kind != Kind::Agent {
            continue;
        }
        let bytes = mls::card_bytes(group.extensions(), &leaf.subject_key)?.ok_or(Failure::Mls)?;
        let card = agent_card::verify(bytes).map_err(|_| Failure::Mls)?;
        present.insert(leaf.subject_key);
        let can_remove =
            chat.kind != ChatKind::Agent && mls::may_remove_agent(state.as_ref(), &actor, &leaf);
        rows.extend(describe(
            conn,
            &chat,
            &session.identity,
            &people,
            &card,
            Some(can_remove),
        )?);
    }
    let now = unix_seconds();
    for proposal in agent_votes::list(conn, id)? {
        if present.contains(&proposal.binding.agent_key)
            || proposal.binding.expires_at <= now
            || proposal.state != agent_votes::State::Open
        {
            continue;
        }
        let Some(card) = proposal
            .card
            .as_deref()
            .and_then(|bytes| agent_card::verify(bytes).ok())
        else {
            continue;
        };
        if card.agent_key() != Ok(proposal.binding.agent_key)
            || card.sponsor_key() != Ok(proposal.binding.sponsor)
        {
            return Err(Failure::Store);
        }
        rows.extend(describe(
            conn,
            &chat,
            &session.identity,
            &people,
            &card,
            None,
        )?);
    }
    Ok(ChatAgents::List { agents: rows })
}

fn describe(
    conn: &Connection,
    chat: &Chat,
    me: &[u8; 32],
    people: &[Member],
    card: &AgentCard,
    can_remove: Option<bool>,
) -> Result<Option<ChatAgent>, StoreError> {
    let key = card.agent_key().map_err(|_| StoreError::Db)?;
    let sponsor = card.sponsor_key().map_err(|_| StoreError::Db)?;
    let answers = agent_votes::answers(conn, &chat.id, &key)?;
    let voters = policy::voters(chat, people, &sponsor);
    let (tally, decision) = policy::tally(&voters, &answers);
    let present = can_remove.is_some();
    if !present && decision != policy::Settled::Open {
        return Ok(None);
    }
    let mine = match (sponsor == *me, answers.get(me)) {
        (true, _) | (_, Some(true)) => Consent::Allowed,
        (_, Some(false)) => Consent::Refused,
        (_, None) => Consent::NotYet,
    };
    let setting = if sponsor == *me {
        agent_activity::setting_get(conn, &key, &chat.id)?.map(|(setting, _)| setting)
    } else {
        None
    };
    Ok(Some(ChatAgent {
        badge: badge(conn, chat, me, card, &key, &sponsor)?,
        present,
        joined_at: if present {
            messages::agent_joined_at(conn, &chat.id, &key)?
        } else {
            None
        },
        can_vote: !present && mine == Consent::NotYet && voters.contains(me),
        can_remove: can_remove.unwrap_or(false),
        mine,
        tally,
        working: present
            && agent_status::working(conn, &chat.id, &key, crate::clock::unix_millis())?,
        setting,
    }))
}

pub(crate) fn historical_badge(
    conn: &Connection,
    chat: &Chat,
    me: &[u8; 32],
    key: &[u8; 32],
) -> Result<Option<AgentBadge>, StoreError> {
    let Some(card) = agent_cards::get(conn, key)? else {
        return Ok(None);
    };
    let sponsor = card.sponsor_key().map_err(|_| StoreError::Db)?;
    badge(conn, chat, me, &card, key, &sponsor).map(Some)
}

fn badge(
    conn: &Connection,
    chat: &Chat,
    me: &[u8; 32],
    card: &AgentCard,
    key: &[u8; 32],
    sponsor: &[u8; 32],
) -> Result<AgentBadge, StoreError> {
    let sponsor_is_me = sponsor == me;
    let sponsor_name = members::name(conn, &chat.id, sponsor)?;
    let agent_id = if sponsor_is_me {
        agents::by_key(conn, key)?.map(|row| row.id)
    } else {
        None
    };
    Ok(AgentBadge {
        member_id: member_id(key),
        agent_id,
        label: card.shown_label(),
        ai: card
            .ai
            .shown_name()
            .zip(card.ai.shown_vendor())
            .map(|(name, vendor)| AiLine { name, vendor }),
        sponsor_name,
        sponsor_is_me,
        host: card.shown_host(),
        expires_at: i64::try_from(card.expires_at).map_err(|_| StoreError::Db)?,
    })
}
