//! Explicit sponsor consent and durable reconciliation (ARCHITECTURE.md §6;
//! docs/guidelines/agents.md A3, A5; docs/guidelines/envelopes.md E2).

mod recovery;

use std::collections::HashSet;

use ed25519_dalek::VerifyingKey;

use super::outcome::{DecidePairing, PairingDecision, Roles, Scope};
use super::pairing::{Refusal, Sponsor, failure};
use super::wire;
use super::{pairing_payload, state};
use crate::agent_card::{self, AgentCard, MAX_CHATS, Role};
use crate::codec::b64url;
use crate::credential::{self, Kind};
use crate::engine::Core;
use crate::outcome::{ChatKind, Event, NoticeKind};
use crate::session::{Failure, Session};
use crate::store::agent_decisions::{self, PendingDecision};
use crate::store::agents::{self, State, StoredAgent};
use crate::store::chats::{self, ChatState};
use crate::text::clean_name;

struct ScopeForCard {
    labels: Vec<String>,
    ids: Vec<String>,
    scope: Scope,
    roles: Vec<Role>,
    approved_on: String,
}

impl Core {
    pub async fn decide_pairing(&self, id: &str, decision: PairingDecision) -> DecidePairing {
        let _turn = self.inner.pairings.turn.lock().await;
        let result = self.decide_pairing_inner(id, decision).await;
        result.unwrap_or_else(|error| match failure(&error) {
            Refusal::Ended => DecidePairing::Ended,
            Refusal::Rate => DecidePairing::RateLimited,
            Refusal::Unreachable => DecidePairing::Unreachable,
            Refusal::Other => DecidePairing::Failed,
        })
    }

    async fn decide_pairing_inner(
        &self,
        id: &str,
        decision: PairingDecision,
    ) -> Result<DecidePairing, Failure> {
        let sponsor = self.sponsor().await?;
        if let Some(saved) = self
            .with_session(|session| {
                if !sponsor.matches(session) {
                    return Err(Failure::State);
                }
                Ok(agent_decisions::get(session.store.conn(), id)?)
            })
            .await?
        {
            if saved.device_id != sponsor.device_id {
                return Ok(DecidePairing::Ended);
            }
            // A different tap cannot overwrite previously saved consent.
            return self.advance_approval(&sponsor, &saved, false).await;
        }
        let prepared = match decision {
            PairingDecision::Refuse => {
                let held = self.inner.pairings.pending.lock().await;
                if !held.as_ref().is_some_and(|pending| {
                    pending.is(id)
                        && !pending.expired()
                        && pending.sponsor.device_id == sponsor.device_id
                }) {
                    return Ok(DecidePairing::Ended);
                }
                drop(held);
                wire::decide(&sponsor.net, id, wire::Decision::Refuse).await?;
                self.inner.pairings.pending.lock().await.take();
                return Ok(DecidePairing::Refused);
            }
            PairingDecision::Approve(scope) => {
                match self.prepare_approval(&sponsor, id, scope).await? {
                    Ok(data) => data,
                    Err(refused) => return Ok(refused),
                }
            }
        };
        self.with_session(|session| {
            if !sponsor.matches(session) {
                return Err(Failure::State);
            }
            let saved = session.save(|tx| agent_decisions::begin(tx, &prepared))?;
            if !saved {
                return Err(Failure::State);
            }
            Ok(())
        })
        .await?;
        self.inner.pairings.pending.lock().await.take();
        self.wake_agents();
        self.advance_approval(&sponsor, &prepared, true).await
    }

    async fn prepare_approval(
        &self,
        sponsor: &Sponsor,
        id: &str,
        scope: Scope,
    ) -> Result<Result<PendingDecision, DecidePairing>, Failure> {
        let resolved = self
            .with_session(|session| {
                if !sponsor.matches(session) {
                    return Err(Failure::State);
                }
                scope_for_card(session, scope)
            })
            .await?;
        let resolved = match resolved {
            Ok(scope) => scope,
            Err(refused) => return Ok(Err(refused)),
        };
        let vault = self
            .read_vault()
            .await
            .map_err(|_| Failure::State)?
            .ok_or(Failure::State)?;
        if vault.identity.verifying_key().to_bytes() != sponsor.identity {
            return Err(Failure::State);
        }
        let held = self.inner.pairings.pending.lock().await;
        let Some(pending) = held.as_ref().filter(|pending| {
            pending.is(id) && !pending.expired() && pending.sponsor.device_id == sponsor.device_id
        }) else {
            return Ok(Err(DecidePairing::Ended));
        };
        let Some((session, details)) = pending.confirmed() else {
            return Ok(Err(DecidePairing::Invalid));
        };
        let now = sponsor.now();
        let start = u64::try_from(now).map_err(|_| Failure::State)?;
        let end = super::agent_end(start, resolved.scope.days);
        let expires_at = i64::try_from(end).map_err(|_| Failure::State)?;
        let subject = VerifyingKey::from_bytes(&details.agent_key).map_err(|_| Failure::Policy)?;
        let envelope = credential::build(&vault.identity, &subject, Kind::Agent, Some(end));
        let card = AgentCard {
            v: 1,
            agent_key: b64url(&details.agent_key),
            sponsor: b64url(&sponsor.identity),
            label: resolved.scope.label,
            host: details.metadata.machine.clone(),
            ai: pending.app().map_or_else(
                || agent_card::AiLine {
                    name: resolved.scope.ai.name,
                    vendor: resolved.scope.ai.vendor,
                    proven_url: None,
                },
                |app| app.ai_line(),
            ),
            roles: resolved.roles,
            chats: resolved.ids,
            expires_at: end,
        };
        let card = agent_card::sign(&vault.identity, &card).map_err(|_| Failure::Policy)?;
        let expiry = wire::utc_timestamp(end).ok_or(Failure::State)?;
        let sealed_reply = pairing_payload::seal_reply(
            session,
            id,
            &envelope,
            &card,
            &resolved.approved_on,
            &resolved.labels,
            expiry.get(..10).ok_or(Failure::State)?,
        )
        .map_err(|_| Failure::Policy)?;
        Ok(Ok(PendingDecision {
            pairing_id: id.to_owned(),
            device_id: sponsor.device_id.clone(),
            agent_key: details.agent_key,
            envelope,
            card,
            sealed_reply,
            approved_on: resolved.approved_on,
            expires_at,
            created_at: now,
            not_before: now,
        }))
    }

    /// At most one saved approval per loop turn. Recovery never needs the
    /// original password, host claim, or the in-memory CPace exchange.
    pub(super) async fn recover_approval(&self, sponsor: &Sponsor) -> Result<(), Failure> {
        let Ok(_turn) = self.inner.pairings.turn.try_lock() else {
            return Ok(());
        };
        let saved = self
            .with_session(|session| {
                if !sponsor.matches(session) {
                    return Err(Failure::State);
                }
                Ok(agent_decisions::due(
                    session.store.conn(),
                    &sponsor.device_id,
                    sponsor.now(),
                )?)
            })
            .await?;
        if let Some(saved) = saved {
            self.advance_approval(sponsor, &saved, false).await?;
        }
        Ok(())
    }

    async fn advance_approval(
        &self,
        sponsor: &Sponsor,
        data: &PendingDecision,
        first: bool,
    ) -> Result<DecidePairing, Failure> {
        let resolution = recovery::resolve(&sponsor.net, data, first).await;
        let Some(agent) = resolution.agent else {
            self.with_session(|session| {
                if !sponsor.matches(session) {
                    return Err(Failure::State);
                }
                session.save(|tx| {
                    if resolution.terminal {
                        agent_decisions::clear(tx, &data.pairing_id, &data.device_id)?;
                    } else {
                        let retry_at = resolution
                            .retry_at
                            .unwrap_or_else(|| sponsor.now().saturating_add(60));
                        agent_decisions::postpone(tx, &data.pairing_id, &data.device_id, retry_at)?;
                    }
                    Ok(())
                })?;
                Ok(())
            })
            .await?;
            return Ok(resolution.outcome);
        };
        let id = agent.id.clone();
        let revoked = agent.revoked_at.is_some();
        self.with_session(|session| {
            if !sponsor.matches(session) {
                return Err(Failure::State);
            }
            let card = agent_card::verify(&data.card).map_err(|_| Failure::State)?;
            let row = StoredAgent {
                id: agent.id,
                key: data.agent_key,
                label: card.shown_label(),
                card: Some(data.card.clone()),
                envelope: Some(data.envelope.clone()),
                chat_id: None,
                state: if agent.revoked_at.is_some() {
                    State::Revoked
                } else {
                    State::Joining
                },
                needs_renewal: false,
                expires_at: card.expires_at,
                last_seen_at: agent.last_seen_at.and_then(|at| u64::try_from(at).ok()),
                approved_on: data.approved_on.clone(),
                tried_at: None,
                created_at: u64::try_from(data.created_at).map_err(|_| Failure::State)?,
            };
            let observed_until = u64::try_from(agent.expires_at).map_err(|_| Failure::State)?;
            session.save(|tx| {
                let held = agents::by_id(tx, &row.id)?;
                if held.as_ref().is_some_and(|held| held.key != row.key) {
                    return Err(crate::store::StoreError::Db);
                }
                if revoked && held.is_some() {
                    state::revoke_in(tx, &row.id, &row.key, row.created_at)?;
                }
                if agents::upsert(tx, &row)? && !revoked && held.is_none() {
                    state::queue_notice(tx, &row, NoticeKind::AgentPaired)?;
                }
                agents::seen(tx, &row.id, observed_until, row.last_seen_at, revoked)?;
                agent_decisions::clear(tx, &data.pairing_id, &data.device_id)?;
                Ok(())
            })?;
            Ok(())
        })
        .await?;
        self.emit(Event::AgentsChanged);
        self.wake_agents();
        Ok(if revoked {
            DecidePairing::Ended
        } else {
            DecidePairing::Approved {
                agent_id: id,
                chat_id: None,
            }
        })
    }
}

fn scope_for_card(
    session: &Session,
    mut scope: Scope,
) -> Result<Result<ScopeForCard, DecidePairing>, Failure> {
    let roles = card_roles(scope.roles);
    if roles.is_empty() || !(1..=30).contains(&scope.days) {
        return Ok(Err(DecidePairing::Invalid));
    }
    let (Some(label), Some(ai), Some(vendor)) = (
        clean_name(&scope.label),
        clean_name(&scope.ai.name),
        clean_name(&scope.ai.vendor),
    ) else {
        return Ok(Err(DecidePairing::Invalid));
    };
    scope.label = label;
    scope.ai.name = ai;
    scope.ai.vendor = vendor;
    if scope.chats.len() > MAX_CHATS {
        return Ok(Err(DecidePairing::NotInScope));
    }
    let mut labels = Vec::with_capacity(scope.chats.len());
    let mut ids = Vec::with_capacity(scope.chats.len());
    let mut seen = HashSet::new();
    for local_id in &scope.chats {
        let Some(chat) = chats::by_id(session.store.conn(), local_id)? else {
            return Ok(Err(DecidePairing::NotInScope));
        };
        if chat.internal
            || !matches!(chat.kind, ChatKind::Person | ChatKind::Group)
            || chat.state != ChatState::Active
            || !seen.insert(local_id)
        {
            return Ok(Err(DecidePairing::NotInScope));
        }
        ids.push(b64url(&chat.mls_group_id));
        labels.push(
            chat.name
                .or(chat.name_from_invite)
                .unwrap_or_else(|| "Unnamed chat".into()),
        );
    }
    let account = session.account()?;
    Ok(Ok(ScopeForCard {
        labels,
        ids,
        scope,
        roles,
        approved_on: account.device_name.unwrap_or(account.name),
    }))
}

fn card_roles(roles: Roles) -> Vec<Role> {
    [
        (roles.read, Role::Read),
        (roles.send, Role::Send),
        (roles.react, Role::React),
        (roles.ask, Role::Ask),
        (roles.send_files, Role::SendFiles),
    ]
    .into_iter()
    .filter_map(|(on, role)| on.then_some(role))
    .collect()
}
