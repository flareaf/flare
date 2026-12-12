//! Journal a sponsor's explicit renewal before sending it, then deliver the
//! confirmed exact bytes inside MLS (docs/guidelines/agents.md A3;
//! docs/guidelines/envelopes.md E1, E2, E4; ARCHITECTURE.md §6).

use ed25519_dalek::{SigningKey, VerifyingKey};
use rusqlite::Connection;

use super::{bound_card, exact_agent, exact_row, indeterminate, observe, queue_renewal, roster};
use crate::agent_card::{self, AgentCard};
use crate::agents::outcome::RenewAgent;
use crate::agents::pairing::Sponsor;
use crate::agents::wire::{self, Agent, Credential};
use crate::credential::{self, Kind};
use crate::engine::Core;
use crate::net::NetError;
use crate::session::Failure;
use crate::store::StoreError;
use crate::store::agent_renewals::{self, PendingRenewal};
use crate::store::agents::{self, State, StoredAgent};

impl Core {
    pub async fn renew_agent(&self, id: &str, days: u8) -> RenewAgent {
        if !(1..=30).contains(&days) {
            return RenewAgent::Failed;
        }
        let _turn = self.inner.pairings.turn.lock().await;
        match self.renew_agent_inner(id, days).await {
            Ok(outcome) => outcome,
            Err(Failure::Net(NetError::Unreachable)) => RenewAgent::Unreachable,
            Err(_) => RenewAgent::Failed,
        }
    }

    async fn renew_agent_inner(&self, id: &str, days: u8) -> Result<RenewAgent, Failure> {
        let sponsor = self.sponsor().await?;
        let Some(row) = self.bound_agent(&sponsor, id).await? else {
            return Ok(RenewAgent::NoSuchAgent);
        };
        let saved = self
            .with_session(|session| {
                if !sponsor.matches(session) {
                    return Err(Failure::State);
                }
                Ok(agent_renewals::get(session.store.conn(), id)?)
            })
            .await?;
        if let Some(saved) = saved {
            // A new tap must not replace an unresolved, explicitly signed renewal.
            let result = self.resume_renewal(&sponsor, &row, &saved).await;
            return self.retry_unresolved(&sponsor, &row, result).await;
        }
        if row.state == State::Revoked {
            return Ok(RenewAgent::NoSuchAgent);
        }
        let listed = roster(&sponsor).await?;
        let Some(actor) = exact_agent(&listed, &row)? else {
            return Ok(RenewAgent::NoSuchAgent);
        };
        let expires = crate::agents::agent_end(sponsor.net.client.cell_now(), days);
        let baseline = row.expires_at.max(agent_expiry(actor)?);
        if actor.revoked_at.is_some() || expires <= baseline {
            return self.finish_renewal(&sponsor, &row, None, actor).await;
        }
        let plan = {
            let vault = self
                .read_vault()
                .await
                .map_err(|_| Failure::State)?
                .ok_or(Failure::State)?;
            if vault.identity.verifying_key().to_bytes() != sponsor.identity {
                return Err(Failure::State);
            }
            build_renewal(&vault.identity, &sponsor.identity, &row, expires)?
        };
        let stored = self
            .with_session(|session| {
                if !sponsor.matches(session) {
                    return Err(Failure::State);
                }
                session.save(|tx| {
                    let held = exact_row(tx, &row)?;
                    if held.state == State::Revoked || held.expires_at >= expires {
                        return Ok(Some(outcome_without_renewal(&held)));
                    }
                    if held.card != row.card
                        || held.envelope != row.envelope
                        || !agent_renewals::begin(tx, &plan)?
                    {
                        return Err(StoreError::Db);
                    }
                    Ok(None)
                })
            })
            .await?;
        if let Some(outcome) = stored {
            return Ok(outcome);
        }
        // Wake the durable retry worker even if the caller loses its answer.
        self.wake_agents();
        let result = self.post_renewal(&sponsor, &row, &plan).await;
        self.retry_unresolved(&sponsor, &row, result).await
    }

    /// A restart never needs the issuing tap or an unconfirmed HTTP answer.
    pub(crate) async fn recover_renewal(&self, sponsor: &Sponsor) -> Result<(), Failure> {
        let Ok(_turn) = self.inner.pairings.turn.try_lock() else {
            return Ok(());
        };
        let saved = self
            .with_session(|session| {
                if !sponsor.matches(session) {
                    return Err(Failure::State);
                }
                let now = sponsor.net.client.cell_now();
                Ok(agent_renewals::next(session.store.conn(), now)?)
            })
            .await?;
        if let Some(saved) = saved {
            let row = self
                .bound_agent(sponsor, &saved.agent_id)
                .await?
                .ok_or(Failure::State)?;
            let result = self.resume_renewal(sponsor, &row, &saved).await;
            self.retry_unresolved(sponsor, &row, result).await?;
        }
        Ok(())
    }

    async fn resume_renewal(
        &self,
        sponsor: &Sponsor,
        row: &StoredAgent,
        saved: &PendingRenewal,
    ) -> Result<RenewAgent, Failure> {
        check_plan(saved, row, &sponsor.identity)?;
        if row.state == State::Revoked {
            self.update_journal(sponsor, row, None).await?;
            return Ok(RenewAgent::NoSuchAgent);
        }
        let listed = roster(sponsor).await?;
        let Some(actor) = exact_agent(&listed, row)? else {
            self.update_journal(sponsor, row, None).await?;
            return Ok(RenewAgent::NoSuchAgent);
        };
        if actor.revoked_at.is_some()
            || row.expires_at > saved.expires_at
            || agent_expiry(actor)? >= saved.expires_at
        {
            return self.finish_renewal(sponsor, row, Some(saved), actor).await;
        }
        if saved.expires_at <= sponsor.net.client.cell_now() {
            self.update_journal(sponsor, row, None).await?;
            return Ok(RenewAgent::Failed);
        }
        self.post_renewal(sponsor, row, saved).await
    }

    async fn post_renewal(
        &self,
        sponsor: &Sponsor,
        row: &StoredAgent,
        plan: &PendingRenewal,
    ) -> Result<RenewAgent, Failure> {
        let expiry = i64::try_from(plan.expires_at).map_err(|_| Failure::State)?;
        let credential = Credential::new(&plan.envelope, expiry)?;
        let error = match wire::renew(&sponsor.net, &row.id, &credential).await {
            Ok(actor)
                if actor.id == row.id
                    && actor.agent_key == row.key
                    && actor.expires_at == expiry =>
            {
                return self.finish_renewal(sponsor, row, Some(plan), &actor).await;
            }
            Ok(_) => NetError::Unexpected.into(),
            Err(error) => error,
        };
        let refused = matches!(&error, Failure::Net(error) if matches!(error.status(), Some(404 | 409 | 422)));
        if (refused || indeterminate(&error))
            && let Ok(listed) = roster(sponsor).await
        {
            match exact_agent(&listed, row)? {
                Some(actor)
                    if actor.revoked_at.is_some() || agent_expiry(actor)? >= plan.expires_at =>
                {
                    return self.finish_renewal(sponsor, row, Some(plan), actor).await;
                }
                None => {
                    self.update_journal(sponsor, row, None).await?;
                    return Ok(RenewAgent::NoSuchAgent);
                }
                Some(_) if refused => self.update_journal(sponsor, row, None).await?,
                Some(_) => {}
            }
        }
        Err(error)
    }

    async fn finish_renewal(
        &self,
        sponsor: &Sponsor,
        row: &StoredAgent,
        plan: Option<&PendingRenewal>,
        actor: &Agent,
    ) -> Result<RenewAgent, Failure> {
        if actor.id != row.id || actor.agent_key != row.key {
            return Err(NetError::Unexpected.into());
        }
        let now = sponsor.net.client.cell_now();
        let expiry = agent_expiry(actor)?;
        let (outcome, changed) = self
            .with_session(|session| {
                if !sponsor.matches(session) {
                    return Err(Failure::State);
                }
                session.save(|tx| {
                    let changed = observe(tx, std::slice::from_ref(actor), now)?;
                    let held = exact_row(tx, row)?;
                    let mut outcome = outcome_without_renewal(&held);
                    let mut installed = false;
                    if let Some(plan) = plan {
                        if held.state != State::Revoked
                            && expiry == plan.expires_at
                            && expiry == held.expires_at
                        {
                            installed = install_renewal(tx, &held, plan, &sponsor.identity, now)?;
                            outcome = RenewAgent::Renewed {
                                expires_at: actor.expires_at,
                            };
                        }
                        agent_renewals::clear(tx, &row.id)?;
                    }
                    Ok((outcome, changed || installed))
                })
            })
            .await?;
        if changed {
            self.agent_roster_changed();
        }
        Ok(outcome)
    }

    async fn retry_unresolved(
        &self,
        sponsor: &Sponsor,
        row: &StoredAgent,
        result: Result<RenewAgent, Failure>,
    ) -> Result<RenewAgent, Failure> {
        if let Err(error) = &result {
            let retry_after = match error {
                Failure::Net(error) => error.retry_after(),
                _ => None,
            };
            let now = sponsor.net.client.cell_now();
            let retry_at = now.saturating_add(retry_after.unwrap_or(60));
            self.update_journal(sponsor, row, Some(retry_at)).await?;
        }
        result
    }

    async fn update_journal(
        &self,
        sponsor: &Sponsor,
        row: &StoredAgent,
        retry_at: Option<u64>,
    ) -> Result<(), Failure> {
        self.with_session(|session| {
            if !sponsor.matches(session) {
                return Err(Failure::State);
            }
            session.save(|tx| {
                exact_row(tx, row)?;
                if let Some(retry_at) = retry_at {
                    agent_renewals::postpone(tx, &row.id, retry_at)?;
                } else {
                    agent_renewals::clear(tx, &row.id)?;
                }
                Ok(())
            })
        })
        .await
    }
}

fn agent_expiry(actor: &Agent) -> Result<u64, Failure> {
    u64::try_from(actor.expires_at).map_err(|_| NetError::Unexpected.into())
}

fn outcome_without_renewal(row: &StoredAgent) -> RenewAgent {
    if row.state == State::Revoked {
        RenewAgent::NoSuchAgent
    } else if let Ok(expires_at) = i64::try_from(row.expires_at) {
        RenewAgent::NotExtended { expires_at }
    } else {
        RenewAgent::Failed
    }
}

fn build_renewal(
    signer: &SigningKey,
    identity: &[u8; 32],
    row: &StoredAgent,
    expires_at: u64,
) -> Result<PendingRenewal, Failure> {
    let envelope = row.envelope.as_deref().ok_or(Failure::Policy)?;
    let bytes = row.card.as_deref().ok_or(Failure::Policy)?;
    let mut card = verified_material(envelope, bytes, identity, &row.key)?;
    if card.expires_at > row.expires_at || card.expires_at >= expires_at {
        return Err(Failure::Policy);
    }
    // Roles, scope and the AI disclosure come only from the bound old card.
    card.expires_at = expires_at;
    let bytes = agent_card::sign(signer, &card).map_err(|_| Failure::Policy)?;
    let subject = VerifyingKey::from_bytes(&row.key).map_err(|_| Failure::Policy)?;
    let envelope = credential::build(signer, &subject, Kind::Agent, Some(expires_at));
    Ok(PendingRenewal {
        agent_id: row.id.clone(),
        agent_key: row.key,
        envelope,
        card: bytes,
        expires_at,
    })
}

fn check_plan(
    plan: &PendingRenewal,
    row: &StoredAgent,
    identity: &[u8; 32],
) -> Result<(), Failure> {
    let card = verified_material(&plan.envelope, &plan.card, identity, &row.key)?;
    if plan.agent_id != row.id || plan.agent_key != row.key || card.expires_at != plan.expires_at {
        return Err(Failure::Policy);
    }
    Ok(())
}

fn verified_material(
    envelope: &[u8],
    card: &[u8],
    identity: &[u8; 32],
    key: &[u8; 32],
) -> Result<AgentCard, Failure> {
    let envelope = credential::verify(envelope).map_err(|_| Failure::Policy)?;
    let card = agent_card::verify(card).map_err(|_| Failure::Policy)?;
    if envelope.kind != Kind::Agent
        || envelope.identity_key != *identity
        || envelope.subject_key != *key
        || envelope.not_after != Some(card.expires_at)
        || !bound_card(&card, identity, key)
    {
        return Err(Failure::Policy);
    }
    Ok(card)
}

fn install_renewal(
    conn: &Connection,
    row: &StoredAgent,
    plan: &PendingRenewal,
    identity: &[u8; 32],
    now: u64,
) -> Result<bool, StoreError> {
    if !agents::set_card(conn, &row.id, &plan.card, &plan.envelope, plan.expires_at)? {
        if row.card.as_deref() != Some(plan.card.as_slice())
            || row.envelope.as_deref() != Some(plan.envelope.as_slice())
        {
            return Err(StoreError::Db);
        }
        return queue_held_renewal(conn, row, identity, now);
    }
    let queued = queue_renewal(conn, row, identity, &plan.envelope, &plan.card, now)?;
    agents::set_needs_renewal(conn, &row.id, !queued)?;
    Ok(true)
}

pub(in crate::agents) fn queue_held_renewal(
    conn: &Connection,
    row: &StoredAgent,
    identity: &[u8; 32],
    now: u64,
) -> Result<bool, StoreError> {
    if !row.needs_renewal || row.state != State::Active || row.expires_at <= now {
        return Ok(false);
    }
    let (Some(envelope), Some(card)) = (row.envelope.as_deref(), row.card.as_deref()) else {
        return Ok(false);
    };
    let verified =
        verified_material(envelope, card, identity, &row.key).map_err(|_| StoreError::Db)?;
    if verified.expires_at != row.expires_at
        || !queue_renewal(conn, row, identity, envelope, card, now)?
    {
        return Ok(false);
    }
    agents::set_needs_renewal(conn, &row.id, false)?;
    Ok(true)
}
