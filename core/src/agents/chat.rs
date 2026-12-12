//! Create and recover the sponsor's private agent direct (ARCHITECTURE.md §6;
//! docs/guidelines/agents.md A3–A5, envelopes.md E2, E4).

mod admission;
#[cfg(test)]
mod tests;

pub(crate) use admission::{build_admission, recheck_admission};

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use super::{pairing::Sponsor, wire};
use crate::clock::{unix_millis, unix_seconds};
use crate::codec::{b64url, new_id, random};
use crate::device_book::registered_devices;
use crate::engine::Core;
use crate::groups::{claim::ClaimReply, create, signed_claim};
use crate::mls::{AgentPolicy, GroupState};
use crate::outcome::ChatKind;
use crate::session::{Failure, Session};
use crate::store::agents::{self, ChatOrigin, State, StoredAgent};
use crate::store::chats::{self, ChatState};
use crate::store::{StoreError, leaves, outbox};
use crate::sync::commit::CommitIntent;
use crate::tokens::{delivery_token_hash, key_package_ref};

const RETRY_SECONDS: u64 = 60;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct AgentPackage {
    pub bytes: String,
    pub server_ref: String,
}

impl Core {
    pub(super) async fn advance_agent_chat(&self, sponsor: &Sponsor) -> Result<(), Failure> {
        let now = sponsor.now();
        let ready = self
            .with_session(|session| {
                if !sponsor.matches(session) {
                    return Err(Failure::State);
                }
                Ok(session
                    .store
                    .conn()
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM agents WHERE state = 'joining'
                    AND expires_at > ?1 AND (tried_at IS NULL OR tried_at <= ?2))",
                        rusqlite::params![now, now.saturating_sub(RETRY_SECONDS as i64)],
                        |row| row.get::<_, bool>(0),
                    )
                    .map_err(StoreError::from)?)
            })
            .await?;
        if !ready {
            return Ok(());
        }
        let actors = wire::list(&sponsor.net).await?;
        let Some((attempt, mut origin)) = self
            .with_session(|session| due(session, sponsor, &actors))
            .await?
        else {
            return Ok(());
        };
        if origin.is_none() {
            let Some((claimed, devices)) = self.claim_for_agent(sponsor, &attempt).await? else {
                return Ok(());
            };
            let (prepared, queued) = self
                .with_session(|session| {
                    let Some(agent) = attempt.current(session, sponsor)? else {
                        return Ok((None, false));
                    };
                    prepare(session, &agent, claimed, devices)
                })
                .await?;
            if queued {
                self.inner.wake.notify_one();
            }
            origin = prepared;
        }
        let Some(origin) = origin else { return Ok(()) };
        if !self
            .with_session(|session| Ok(attempt.current(session, sponsor)?.is_some()))
            .await?
        {
            return Ok(());
        }
        // The exact epoch-zero request survives both a lost response and a restart.
        let group_id = create::register(
            &sponsor.net,
            &origin.creation_key,
            &origin.member_ref,
            &origin.token_hash,
        )
        .await?;
        let queued = self
            .with_session(|session| {
                if attempt.current(session, sponsor)?.is_none() {
                    return Ok(false);
                }
                let packages =
                    serde_json::from_str(&origin.packages_json).map_err(|_| Failure::Store)?;
                session.save(|tx| {
                    chats::set_group(tx, &origin.chat_id, &group_id)?;
                    queue(tx, &origin.chat_id, &attempt.id, packages)?;
                    agents::clear_origin(tx, &attempt.id)?;
                    Ok(true)
                })
            })
            .await?;
        if queued {
            self.inner.wake.notify_one();
        }
        Ok(())
    }

    async fn claim_for_agent(
        &self,
        sponsor: &Sponsor,
        attempt: &Attempt,
    ) -> Result<Option<(ClaimReply, Subjects)>, Failure> {
        let snapshot = self
            .with_session(|session| {
                if attempt.current(session, sponsor)?.is_none() {
                    return Ok(None);
                }
                Ok(Some(leaves::snapshot_verified(session.store.conn())?))
            })
            .await?;
        let Some(snapshot) = snapshot else {
            return Ok(None);
        };
        let mut devices = Subjects::new();
        if snapshot {
            devices = registered_devices(&sponsor.net, &sponsor.identity)
                .await?
                .into_iter()
                .map(|device| device.subject_key)
                .collect();
            devices.remove(&sponsor.net.subject_key());
            if !self
                .with_session(|session| Ok(attempt.current(session, sponsor)?.is_some()))
                .await?
            {
                return Ok(None);
            }
        }
        Ok(Some((signed_claim(&sponsor.net).await?, devices)))
    }
}

type Subjects = HashSet<[u8; 32]>;

struct Attempt {
    id: String,
    key: [u8; 32],
    touched: u64,
}

impl Attempt {
    fn current(
        &self,
        session: &Session,
        sponsor: &Sponsor,
    ) -> Result<Option<StoredAgent>, Failure> {
        if !sponsor.matches(session) {
            return Err(Failure::State);
        }
        Ok(
            agents::by_id(session.store.conn(), &self.id)?.filter(|row| {
                row.key == self.key
                    && row.state == State::Joining
                    && row.tried_at == Some(self.touched)
            }),
        )
    }
}

fn due(
    session: &mut Session,
    sponsor: &Sponsor,
    actors: &[wire::Agent],
) -> Result<Option<(Attempt, Option<ChatOrigin>)>, Failure> {
    if !sponsor.matches(session) {
        return Err(Failure::State);
    }
    let now = u64::try_from(sponsor.now()).map_err(|_| Failure::State)?;
    let conn = session.store.conn();
    for agent in agents::joining_due(conn, now.saturating_sub(RETRY_SECONDS))? {
        if agent.card.is_none()
            || agent.expires_at <= now
            || agent
                .tried_at
                .is_some_and(|at| now.saturating_sub(at) < RETRY_SECONDS)
            || !actors.iter().any(|actor| {
                actor.id == agent.id
                    && actor.agent_key == agent.key
                    && actor.last_seen_at.is_some()
                    && actor.revoked_at.is_none()
                    && u64::try_from(actor.expires_at).is_ok_and(|end| end > now)
            })
        {
            continue;
        }
        let origin = agents::origin(conn, &agent.id)?;
        if origin.is_none()
            && let Some(id) = &agent.chat_id
            && (outbox::commit_waiting(conn, id)? || !retryable_chat(conn, id)?)
        {
            continue;
        }
        if session.save(|tx| agents::touch_attempt(tx, &agent.id, now))? {
            return Ok(Some((
                Attempt {
                    id: agent.id,
                    key: agent.key,
                    touched: now,
                },
                origin,
            )));
        }
        return Ok(None);
    }
    Ok(None)
}

fn retryable_chat(conn: &rusqlite::Connection, id: &str) -> Result<bool, StoreError> {
    Ok(chats::by_id(conn, id)?.is_some_and(|chat| {
        chat.kind == ChatKind::Agent && chat.state == ChatState::Active && chat.group_id.is_some()
    }))
}

fn prepare(
    session: &mut Session,
    agent: &StoredAgent,
    claimed: ClaimReply,
    devices: Subjects,
) -> Result<(Option<ChatOrigin>, bool), Failure> {
    if claimed.identity_key != b64url(&session.identity) {
        return Err(Failure::Policy);
    }
    let packages = admission::select_packages(session, agent, claimed.key_packages, devices)?;
    if packages.is_empty() {
        return Ok((None, false));
    }
    if let Some(id) = &agent.chat_id {
        // Settlement may discard an unusable Add. New packages can only
        // retry it in the same registered group, never create another.
        let conn = session.store.conn();
        if outbox::commit_waiting(conn, id)? || !retryable_chat(conn, id)? {
            return Ok((None, false));
        }
        session.save(|tx| queue(tx, id, &agent.id, packages))?;
        return Ok((None, true));
    }
    let mut state = GroupState::new(&agent.label, &session.identity, 2);
    state.agents = AgentPolicy::Allow;
    state.agent_chat = Some(b64url(&agent.key));
    let origin = create_origin(session, agent, &state, packages);
    if origin.is_err() {
        session.discard();
    }
    origin.map(|origin| (Some(origin), false))
}

fn queue(
    tx: &rusqlite::Connection,
    chat_id: &str,
    agent_id: &str,
    packages: Vec<AgentPackage>,
) -> Result<(), StoreError> {
    let intent = CommitIntent::AdmitAgent {
        agent_id: agent_id.to_owned(),
        packages,
    };
    outbox::queue_intent(tx, chat_id, &intent, unix_seconds())
}

fn create_origin(
    session: &mut Session,
    agent: &StoredAgent,
    state: &GroupState,
    packages: Vec<AgentPackage>,
) -> Result<ChatOrigin, Failure> {
    let member_ref = key_package_ref(&random::<32>(), &session.net.client.cell().host);
    let group = session.mls.create_group(Some(state), &member_ref)?;
    let origin = ChatOrigin {
        chat_id: new_id(),
        creation_key: create::creation_key(),
        member_ref,
        token_hash: delivery_token_hash(&session.mls.token(&group)?),
        packages_json: serde_json::to_string(&packages).map_err(|_| Failure::Store)?,
    };
    session.save(|tx| {
        chats::insert(
            tx,
            &chats::NewChat {
                id: &origin.chat_id,
                group_id: None,
                mls_group_id: group.group_id().as_slice(),
                peer_identity: Some(&agent.key),
                name_from_invite: None,
                kind: ChatKind::Agent,
            },
            unix_millis(),
        )?;
        chats::set_name(tx, &origin.chat_id, &state.name)?;
        chats::set_can_post(tx, &origin.chat_id, false)?;
        if !agents::set_chat(tx, &agent.id, &origin.chat_id, State::Joining)? {
            return Err(StoreError::Db);
        }
        agents::save_origin(tx, &agent.id, &origin)
    })?;
    Ok(origin)
}
