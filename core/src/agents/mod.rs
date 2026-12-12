//! Sponsor-side agent pairing and lifecycle (ARCHITECTURE.md §6;
//! docs/guidelines/agents.md A3–A5).

pub(crate) mod activity;
mod activity_outcome;
pub(crate) mod add;
pub(crate) mod agent_panel;
mod approval;
pub(crate) mod asks;
pub(crate) mod chat;
pub(crate) mod consent_gate;
pub(crate) mod conversation_consent;
mod conversation_outcome;
mod conversation_remove;
pub(crate) mod held;
mod held_preview;
pub mod host;
mod host_outcome;
mod manage;
pub mod oauth;
pub(crate) mod offers;
mod pairing;
pub mod pairing_payload;
mod policy;
pub(crate) mod proposal_delivery;
pub(crate) mod scope;
pub(crate) mod state;
pub(crate) mod timeline;
mod vote_intent;
mod wire;

pub mod outcome;
pub(crate) use chat::AgentPackage;
pub(crate) use pairing::Pairings;

use std::time::Duration;
use tokio::time::Instant;

use crate::clock::UNCORRECTED_SECS;
use crate::engine::Core;
use crate::session::Failure;

/// When an agent's credential for `days` ends, by the sponsor's clock at
/// `now`. The cell and the host hold the end to 30 days by the cell's clock
/// (A3), which the sponsor's may lead by `UNCORRECTED_SECS` plus the second
/// each clock truncates, so the end falls twice that short of the days.
pub(crate) fn agent_end(now: u64, days: u8) -> u64 {
    (now + u64::from(days) * 86_400).saturating_sub(2 * UNCORRECTED_SECS.unsigned_abs())
}

impl Core {
    pub(crate) fn wake_agents(&self) {
        self.inner.agents_wake.notify_one();
        self.inner.wake.notify_one();
    }

    pub(crate) async fn run_agents(&self) {
        let mut roster_at = Instant::now();
        loop {
            let work = self.agent_work(&mut roster_at).await.unwrap_or(None);
            let expiry = self.inner.pairings.expiry().await;
            let working = self.expire_working().await.unwrap_or(None);
            if let Some(delay) = work.into_iter().chain(expiry).chain(working).min() {
                tokio::select! {
                    () = self.inner.agents_wake.notified() => (),
                    () = tokio::time::sleep(delay) => (),
                }
            } else {
                self.inner.agents_wake.notified().await;
            }
        }
    }

    async fn agent_work(&self, roster_at: &mut Instant) -> Result<Option<Duration>, Failure> {
        let Ok(sponsor) = self.sponsor().await else {
            return Ok(None);
        };
        let _ = self.recover_approval(&sponsor).await;
        let _ = self.recover_renewal(&sponsor).await;
        let _ = self.advance_agent_chat(&sponsor).await;
        let now = sponsor.now();
        let (next, has_agents) = self
            .with_session(|session| {
                if !sponsor.matches(session) {
                    return Err(Failure::State);
                }
                Ok(session
                    .store
                    .conn()
                    .query_row(
                        "SELECT (SELECT min(due) FROM (
                    SELECT not_before AS due FROM agent_decisions WHERE device_id = ?1
                    UNION ALL SELECT not_before FROM agent_renewals
                    UNION ALL SELECT CASE
                        WHEN tried_at > ?2 - 60 THEN tried_at + 60
                        WHEN created_at > ?2 - 120 THEN ?2 + 2 ELSE ?2 + 60 END
                    FROM agents WHERE state = 'joining' AND expires_at > ?2
                )), EXISTS (SELECT 1 FROM agents WHERE state <> 'revoked')",
                        rusqlite::params![sponsor.device_id, now],
                        |row| Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, bool>(1)?)),
                    )
                    .map_err(crate::store::StoreError::from)?)
            })
            .await?;
        if !has_agents {
            *roster_at = Instant::now();
        } else if Instant::now() >= *roster_at {
            // Another sponsor can lose power between the cell's DELETE and
            // its own notice. Only a signed, exact-key revocation is applied.
            let _ = self.refresh_agents(&sponsor).await;
            *roster_at = Instant::now() + Duration::from_secs(60);
        }
        Ok(next
            .map(|next| Duration::from_secs(next.saturating_sub(now).max(2) as u64))
            .into_iter()
            .chain(has_agents.then(|| roster_at.saturating_duration_since(Instant::now())))
            .min())
    }
}

#[cfg(test)]
mod tests {
    use super::agent_end;
    use crate::clock::Skew;

    #[test]
    fn a_30_day_end_from_a_clock_off_the_cells_stays_within_30_days_of_it() {
        // The cell's and the host's bound (A3): an end at most 30 days after
        // the cell's clock, a second later than the sponsor read it.
        let cell = 1_765_000_000_u64;
        for lead in -120..=120_i64 {
            let device = cell.saturating_add_signed(lead);
            let skew = Skew::new();
            skew.observe(cell, device);
            let sponsor = device.saturating_add_signed(skew.offset().unwrap_or(0));
            let end = agent_end(sponsor + 1, 30);
            assert!(end <= cell + 30 * 86_400, "a sponsor {lead} s ahead");
            assert!(end > cell + 29 * 86_400, "a sponsor {lead} s ahead");
        }
    }
}
