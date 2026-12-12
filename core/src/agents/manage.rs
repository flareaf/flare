//! A sponsor's local roster and revocation (ARCHITECTURE.md §6;
//! docs/guidelines/agents.md A3–A4, app.md F3 and envelopes.md E2).

mod deletion;
mod renewal;
#[cfg(test)]
mod tests;

pub(super) use renewal::queue_held_renewal;

use std::collections::HashSet;

use rusqlite::{Connection, OptionalExtension, params};

use super::outcome::{AgentRoom, AgentSummary, Agents, AiLine, RevokeAgent, Roles};
use super::pairing::Sponsor;
use super::state;
use super::wire::{self, Agent};
use crate::agent_card::{self, AgentCard, Role};
use crate::clock::{unix_millis, unix_seconds};
use crate::codec::{b64url, new_id, unb64url};
use crate::content::{Body, Envelope};
use crate::engine::Core;
use crate::net::NetError;
use crate::outcome::{ChatKind, Event, NoticeKind};
use crate::session::Failure;
use crate::store::agents::{self, State, StoredAgent};
use crate::store::chats::{self, ChatState};
use crate::store::{StoreError, agent_activity, agent_cards, agent_status, outbox};

impl Core {
    pub async fn agents(&self) -> Agents {
        let sponsor = self.sponsor().await.ok();
        if let Some(sponsor) = &sponsor
            && let Err(error) = self.refresh_agents(sponsor).await
            && !matches!(error, Failure::Net(_))
        {
            return Agents::Failed;
        }
        let listed = self
            .with_session(|session| {
                if sponsor
                    .as_ref()
                    .is_some_and(|sponsor| !sponsor.matches(session))
                {
                    return Err(Failure::State);
                }
                let conn = session.store.conn();
                agents::list(conn)?
                    .into_iter()
                    .map(|row| summary(conn, &session.identity, row))
                    .collect::<Result<Vec<_>, _>>()
            })
            .await;
        match listed {
            Ok(agents) => Agents::List { agents },
            Err(_) => Agents::Failed,
        }
    }

    /// A signed observation supplements known local bindings. Missing rows
    /// and rows with different keys cannot erase, create or relabel agents.
    pub(crate) async fn refresh_agents(&self, sponsor: &Sponsor) -> Result<(), Failure> {
        let listed = roster(sponsor).await?;
        let now = sponsor.net.client.cell_now();
        let changed = self
            .with_session(|session| {
                if !sponsor.matches(session) {
                    return Err(Failure::State);
                }
                session.save(|tx| observe(tx, &listed, now))
            })
            .await?;
        if changed {
            self.emit(Event::ChatsChanged);
            self.agent_roster_changed();
        }
        Ok(())
    }

    pub async fn revoke_agent(&self, id: &str) -> RevokeAgent {
        match self.revoke_agent_inner(id).await {
            Ok(outcome) => outcome,
            Err(Failure::Net(NetError::Unreachable)) => RevokeAgent::Unreachable,
            Err(_) => RevokeAgent::Failed,
        }
    }

    async fn revoke_agent_inner(&self, id: &str) -> Result<RevokeAgent, Failure> {
        let sponsor = self.sponsor().await?;
        let Some(row) = self.bound_agent(&sponsor, id).await? else {
            return Ok(RevokeAgent::NoSuchAgent);
        };
        if row.state != State::Revoked {
            let listed = roster(&sponsor).await?;
            if exact_agent(&listed, &row)?.is_none_or(|actor| actor.revoked_at.is_none()) {
                revoke_remote(&sponsor, &row).await?;
            }
        }
        let now = sponsor.net.client.cell_now();
        let (chats_left, changed) = self
            .with_session(|session| {
                if !sponsor.matches(session) {
                    return Err(Failure::State);
                }
                session.save(|tx| {
                    let current = exact_row(tx, &row)?;
                    revoke_local(tx, &current, now)
                })
            })
            .await?;
        if changed {
            self.emit(Event::ChatsChanged);
            self.agent_roster_changed();
        }
        Ok(RevokeAgent::Revoked { chats_left })
    }

    async fn bound_agent(
        &self,
        sponsor: &Sponsor,
        id: &str,
    ) -> Result<Option<StoredAgent>, Failure> {
        self.with_session(|session| {
            if !sponsor.matches(session) {
                return Err(Failure::State);
            }
            Ok(agents::by_id(session.store.conn(), id)?)
        })
        .await
    }

    fn agent_roster_changed(&self) {
        self.emit(Event::AgentsChanged);
        self.wake_agents();
    }
}

async fn revoke_remote(sponsor: &Sponsor, row: &StoredAgent) -> Result<(), Failure> {
    let error = match wire::revoke(&sponsor.net, &row.id).await {
        Ok(()) => return Ok(()),
        Err(error) => error,
    };
    let absent = matches!(&error, Failure::Net(error) if error.status() == Some(404) && error.code() == Some("no_such_agent"));
    if (absent || indeterminate(&error))
        && let Ok(listed) = roster(sponsor).await
    {
        // The local pairing binds the id to its key, and neither signed list
        // may contradict that binding. Absence alone is not a lost DELETE.
        match exact_agent(&listed, row)? {
            Some(actor) if actor.revoked_at.is_some() => return Ok(()),
            None if absent => return Ok(()),
            _ => {}
        }
    }
    Err(error)
}

async fn roster(sponsor: &Sponsor) -> Result<Vec<Agent>, Failure> {
    let listed = wire::list(&sponsor.net).await?;
    let mut ids = HashSet::with_capacity(listed.len());
    let mut keys = HashSet::with_capacity(listed.len());
    if listed
        .iter()
        .any(|row| !ids.insert(&row.id) || !keys.insert(&row.agent_key))
    {
        return Err(NetError::Unexpected.into());
    }
    Ok(listed)
}

fn exact_agent<'a>(listed: &'a [Agent], row: &StoredAgent) -> Result<Option<&'a Agent>, Failure> {
    let observed = listed
        .iter()
        .find(|actor| actor.id == row.id || actor.agent_key == row.key);
    if observed.is_some_and(|actor| actor.id != row.id || actor.agent_key != row.key) {
        return Err(NetError::Unexpected.into());
    }
    Ok(observed)
}

fn exact_row(conn: &Connection, row: &StoredAgent) -> Result<StoredAgent, StoreError> {
    agents::by_id(conn, &row.id)?
        .filter(|held| held.key == row.key)
        .ok_or(StoreError::Db)
}

fn indeterminate(error: &Failure) -> bool {
    match error {
        Failure::Net(NetError::Unreachable | NetError::Unexpected) => true,
        Failure::Net(error) => error
            .status()
            .is_some_and(|status| status == 408 || status >= 500),
        _ => false,
    }
}

fn observe(conn: &Connection, listed: &[Agent], now: u64) -> Result<bool, StoreError> {
    let mut changed = false;
    for actor in listed {
        let Some(row) = agents::by_id(conn, &actor.id)?.filter(|row| row.key == actor.agent_key)
        else {
            continue;
        };
        let revoked = actor.revoked_at.is_some();
        if revoked && row.state != State::Revoked {
            revoke_local(conn, &row, now)?;
            changed = true;
        }
        if revoked || row.state != State::Revoked {
            let expires = u64::try_from(actor.expires_at).map_err(|_| StoreError::Db)?;
            let last_seen = actor.last_seen_at.and_then(|at| u64::try_from(at).ok());
            if expires > row.expires_at || last_seen > row.last_seen_at {
                // Revocations are already durable with their Remove intents.
                // Here `seen` only advances the exact row's observed metadata.
                agents::seen(conn, &row.id, expires, last_seen, revoked)?;
                changed = true;
            }
        }
    }
    Ok(changed)
}

fn revoke_local(conn: &Connection, row: &StoredAgent, now: u64) -> Result<(u32, bool), StoreError> {
    let changed = row.state != State::Revoked;
    let count = state::revoke_in(conn, &row.id, &row.key, now)?;
    if changed {
        state::queue_notice(conn, row, NoticeKind::AgentRevoked)?;
    }
    Ok((count, changed))
}

fn bound_card(card: &AgentCard, identity: &[u8; 32], key: &[u8; 32]) -> bool {
    card.agent_key().ok().as_ref() == Some(key)
        && card.sponsor_key().ok().as_ref() == Some(identity)
}

fn summary(
    conn: &Connection,
    identity: &[u8; 32],
    row: StoredAgent,
) -> Result<AgentSummary, Failure> {
    let mut card = row
        .card
        .as_deref()
        .and_then(|bytes| agent_card::verify(bytes).ok())
        .filter(|card| bound_card(card, identity, &row.key));
    if card
        .as_ref()
        .is_none_or(|held| held.expires_at < row.expires_at)
        && let Some(cached) = agent_cards::get(conn, &row.key)?
        && bound_card(&cached, identity, &row.key)
        && card
            .as_ref()
            .is_none_or(|held| cached.expires_at > held.expires_at)
    {
        card = Some(cached);
    }
    let (ai, proven_url, host, roles, chats) = match card {
        Some(card) => (
            card.ai
                .shown_name()
                .zip(card.ai.shown_vendor())
                .map(|(name, vendor)| AiLine { name, vendor }),
            card.ai.proven_url.clone(),
            card.shown_host(),
            Roles {
                read: card.allows(Role::Read),
                send: card.allows(Role::Send),
                react: card.allows(Role::React),
                ask: card.allows(Role::Ask),
                send_files: card.allows(Role::SendFiles),
            },
            scoped_chats(conn, &card.chats, &row.key)?,
        ),
        None => (None, None, None, Roles::default(), Vec::new()),
    };
    Ok(AgentSummary {
        agent_id: row.id,
        chat_id: row.chat_id.filter(|_| row.state != State::Joining),
        label: row.label,
        ai,
        proven_url,
        host,
        roles,
        chats,
        created_at: row.created_at,
        expires_at: i64::try_from(row.expires_at).map_err(|_| Failure::Store)?,
        last_seen_at: row.last_seen_at.and_then(|at| i64::try_from(at).ok()),
        revoked: row.state == State::Revoked,
        app: agent_status::app(conn, &row.key)?,
    })
}

fn scoped_chats(
    conn: &Connection,
    group_ids: &[String],
    key: &[u8; 32],
) -> Result<Vec<AgentRoom>, StoreError> {
    if group_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut query = conn.prepare_cached(
        "SELECT c.id, coalesce(c.name, p.name, c.name_from_invite),
                (c.state = 'active' AND EXISTS(SELECT 1 FROM members m WHERE m.chat_id = c.id AND m.identity = ?2
                       AND m.kind = 'agent' AND m.left_at IS NULL))
         FROM chats c LEFT JOIN contacts p ON p.identity = c.peer_identity AND p.removed = 0
         WHERE c.mls_group_id = ?1 AND c.kind IN ('person', 'group')
           AND c.group_id IS NOT NULL AND c.state <> 'superseded' ORDER BY c.id LIMIT 1",
    )?;
    let mut rooms = Vec::with_capacity(group_ids.len());
    for group in group_ids {
        let mls_id = unb64url(group).ok_or(StoreError::Db)?;
        let local: Option<(String, Option<String>, bool)> = query
            .query_row(params![mls_id, key], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .optional()?;
        if let Some((chat_id, name, present)) = local {
            let setting =
                agent_activity::setting_get(conn, key, &chat_id)?.map(|(setting, _)| setting);
            rooms.push(AgentRoom {
                chat_id,
                present,
                name,
                setting,
            });
        }
    }
    Ok(rooms)
}

fn queue_renewal(
    conn: &Connection,
    row: &StoredAgent,
    identity: &[u8; 32],
    credential: &[u8],
    card: &[u8],
    now: u64,
) -> Result<bool, StoreError> {
    if row.state != State::Active || row.expires_at <= now {
        return Ok(false);
    }
    let Some(id) = row.chat_id.as_deref() else {
        return Ok(false);
    };
    let Some(chat) = chats::by_id(conn, id)? else {
        return Ok(false);
    };
    if chat.kind != ChatKind::Agent
        || chat.state != ChatState::Active
        || !chat.can_post
        || chat.group_id.is_none()
        || chat.peer_identity.as_deref() != Some(row.key.as_slice())
    {
        return Ok(false);
    }
    let exact: bool = conn
        .prepare_cached(
            "SELECT count(*) = 2
                    AND sum(kind = 'agent' AND identity = ?2) = 1
                    AND sum(kind = 'person' AND identity = ?3) = 1
             FROM members WHERE chat_id = ?1 AND left_at IS NULL",
        )?
        .query_row(params![id, row.key, identity], |row| row.get(0))?;
    if !exact {
        return Ok(false);
    }
    let body = Envelope::new(
        new_id(),
        unix_millis(),
        Body::AgentRenewal {
            credential: b64url(credential),
            card: b64url(card),
        },
    )
    .to_bytes()
    .map_err(|_| StoreError::Db)?;
    outbox::queue_message(conn, id, None, &body, unix_seconds())?;
    Ok(true)
}
