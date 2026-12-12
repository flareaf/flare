//! Q31 applies each person's answer before encryption; Q10 counts one
//! authenticated vote per person (ARCHITECTURE.md §6; wireframes 4.7–4.9).

use openmls::prelude::MlsGroup;
use rusqlite::Connection;

use super::outcome::AgentConsentOutcome;
use super::vote_intent::{people, settle};
use crate::clock::{unix_millis, unix_seconds};
use crate::codec::{b64url, new_id, unb64url};
use crate::content::{Body, Envelope};
use crate::credential::Kind;
use crate::engine::Core;
use crate::member_id;
use crate::mls::{self, group_state};
use crate::outcome::Event;
use crate::session::{Failure, Session};
use crate::store::{
    StoreError, agent_votes, chats,
    chats::{Chat, ChatState},
    members::Member,
    outbox,
};

impl Core {
    pub async fn agent_consent(&self, chat_id: &str, id: &str, allow: bool) -> AgentConsentOutcome {
        let outcome = self
            .with_session(|session| vote(session, chat_id, id, allow))
            .await;
        match outcome {
            Ok(AgentConsentOutcome::Sent) => {
                self.emit(Event::MembersChanged {
                    chat_id: chat_id.to_owned(),
                });
                self.emit(Event::ChatsChanged);
                self.inner.wake.notify_one();
                AgentConsentOutcome::Sent
            }
            Ok(outcome) => outcome,
            Err(_) => AgentConsentOutcome::Failed,
        }
    }
}

fn vote(
    session: &mut Session,
    chat_id: &str,
    id: &str,
    allow: bool,
) -> Result<AgentConsentOutcome, Failure> {
    let conn = session.store.conn();
    let Some(chat) = chats::by_id(conn, chat_id)?.filter(|chat| chat.state == ChatState::Active)
    else {
        return Ok(AgentConsentOutcome::NoSuchChat);
    };
    let Some(group) = session
        .mls
        .load_group(&chat.mls_group_id)?
        .filter(MlsGroup::is_active)
    else {
        return Ok(AgentConsentOutcome::NoSuchChat);
    };
    let Some(target) = resolve(conn, &chat, &group, |key| member_id(key) == id)? else {
        return Ok(AgentConsentOutcome::NoSuchAgent);
    };
    if target.sponsor == session.identity {
        return Ok(AgentConsentOutcome::NoSuchAgent);
    }
    let people = people(&group, group_state(&group).as_ref())?;
    let me = session.identity;
    let device = session.net.subject_key();
    session.save(|tx| answer(tx, &chat, &people, (&me, &device), &target.key, allow))?;
    Ok(AgentConsentOutcome::Sent)
}

/// Q31 at an engagement's Accept (docs/guidelines/agents.md A8): the person
/// allows the room's agent as they join, so the composer opens with no
/// second card. Read from the joined group before the transaction.
pub(crate) struct AllowOnJoin {
    agent: [u8; 32],
    people: Vec<Member>,
}

impl AllowOnJoin {
    pub(crate) fn new(group: &MlsGroup, agent: [u8; 32]) -> Result<Self, Failure> {
        let people = people(group, group_state(group).as_ref())?;
        Ok(Self { agent, people })
    }

    /// Records the allow and queues it to the room, in the join's transaction.
    pub(crate) fn save(
        &self,
        tx: &Connection,
        chat: &Chat,
        voter: (&[u8; 32], &[u8; 32]),
    ) -> Result<(), StoreError> {
        answer(tx, chat, &self.people, voter, &self.agent, true)
    }
}

/// This person's answer from this device (`voter`: identity, device),
/// recorded and sent to the room as an `AgentConsent`.
fn answer(
    tx: &Connection,
    chat: &Chat,
    people: &[Member],
    (me, device): (&[u8; 32], &[u8; 32]),
    agent: &[u8; 32],
    allow: bool,
) -> Result<(), StoreError> {
    let at = agent_votes::next_answer_at(tx, &chat.id, agent, me, unix_millis())?;
    let id = new_id();
    let ballot = Ballot {
        by: me,
        allow,
        at,
        id: &id,
    };
    record(tx, chat, people, device, agent, ballot)?;
    let body = Body::AgentConsent {
        agent: b64url(agent),
        allow,
    };
    outbox::queue_control(tx, &chat.id, &Envelope::new(id, at, body), unix_seconds())
}

struct Target {
    key: [u8; 32],
    sponsor: [u8; 32],
}

fn resolve(
    conn: &Connection,
    chat: &Chat,
    group: &MlsGroup,
    matches: impl Fn(&[u8; 32]) -> bool,
) -> Result<Option<Target>, Failure> {
    for leaf in mls::members(group) {
        let (_, leaf) = leaf?;
        if leaf.kind == Kind::Agent && matches(&leaf.subject_key) {
            return Ok(Some(Target {
                key: leaf.subject_key,
                sponsor: leaf.identity,
            }));
        }
    }
    Ok(agent_votes::list(conn, &chat.id)?
        .into_iter()
        .find(|row| {
            row.state == agent_votes::State::Open
                && row.card.is_some()
                && row.binding.expires_at > unix_seconds()
                && matches(&row.binding.agent_key)
        })
        .map(|row| Target {
            key: row.binding.agent_key,
            sponsor: row.binding.sponsor,
        }))
}

pub(crate) struct ReceivedVote<'a> {
    pub agent: &'a str,
    pub ballot: Ballot<'a>,
}

pub(crate) struct Ballot<'a> {
    pub by: &'a [u8; 32],
    pub allow: bool,
    pub at: u64,
    pub id: &'a str,
}

pub(crate) struct PreparedVote<'a> {
    key: [u8; 32],
    people: Vec<Member>,
    ballot: Ballot<'a>,
}

impl PreparedVote<'_> {
    pub(crate) fn save(
        self,
        tx: &Connection,
        chat: &Chat,
        device: &[u8; 32],
    ) -> Result<(bool, bool), StoreError> {
        record(tx, chat, &self.people, device, &self.key, self.ballot)
    }
}

/// One person's received vote, stored with the mailbox cursor. The flag is
/// whether the outbox has more to send.
pub(crate) fn receive(
    session: &mut Session,
    chat: &Chat,
    group: &MlsGroup,
    data: ReceivedVote<'_>,
    seq: u64,
) -> Result<(Vec<Event>, bool), Failure> {
    let device = session.net.subject_key();
    let me = session.me();
    let sender = *data.ballot.by;
    let vote = prepare(session.store.conn(), chat, group, data)?;
    let mut outgoing = false;
    let events = session.save(|tx| {
        crate::store::account::set_since(tx, seq)?;
        let Some(vote) = vote else {
            return Ok(Vec::new());
        };
        let (changed, queued) = vote.save(tx, chat, &device)?;
        outgoing = queued || (changed && sender == me);
        Ok(if changed {
            vec![
                Event::MembersChanged {
                    chat_id: chat.id.clone(),
                },
                Event::ChatsChanged,
            ]
        } else {
            Vec::new()
        })
    })?;
    Ok((events, outgoing))
}

/// The application dispatcher admits only a human MLS author first. A
/// departed person or absent/undisclosed proposal does not receive a vote.
pub(crate) fn prepare<'a>(
    conn: &Connection,
    chat: &Chat,
    group: &MlsGroup,
    data: ReceivedVote<'a>,
) -> Result<Option<PreparedVote<'a>>, Failure> {
    let ballot = data.ballot;
    if data.agent.len() != 43
        || ballot.id.len() != 22
        || ballot.at == 0
        || ballot.at > i64::MAX as u64
    {
        return Ok(None);
    }
    let Some(key) = unb64url(data.agent).and_then(|raw| <[u8; 32]>::try_from(raw).ok()) else {
        return Ok(None);
    };
    if unb64url(ballot.id).is_none_or(|id| id.len() != 16) {
        return Ok(None);
    }
    let state = group_state(group);
    let people = people(group, state.as_ref())?;
    if !people.iter().any(|person| person.identity == *ballot.by) {
        return Ok(None);
    }
    let Some(target) = resolve(conn, chat, group, |candidate| *candidate == key)? else {
        return Ok(None);
    };
    if target.sponsor == *ballot.by {
        return Ok(None);
    }
    Ok(Some(PreparedVote {
        key,
        people,
        ballot,
    }))
}

fn record(
    tx: &Connection,
    chat: &Chat,
    people: &[Member],
    device: &[u8; 32],
    agent: &[u8; 32],
    ballot: Ballot<'_>,
) -> Result<(bool, bool), StoreError> {
    let changed = agent_votes::answer(
        tx,
        &chat.id,
        agent,
        ballot.by,
        ballot.allow,
        ballot.at,
        ballot.id,
    )?;
    if changed && let Some(proposal) = agent_votes::get(tx, &chat.id, agent)? {
        return Ok((true, settle(tx, chat, &proposal, people, device)?));
    }
    Ok((changed, false))
}
