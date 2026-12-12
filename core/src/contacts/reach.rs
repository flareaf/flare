//! Reconcile an account's blinded reach grants at its home cell before
//! advertising them in MLS (docs/guidelines/keys.md K1, K3; envelopes.md E1–E3).

mod change;
mod deletion;
mod ledger;
mod observe;
mod wire;

use std::collections::HashSet;
use std::time::Duration;

use tokio::time::Instant;

use crate::clock::{unix_millis, unix_seconds};
use crate::codec::new_id;
use crate::content::{Body as Content, Envelope};
use crate::engine::Core;
use crate::session::Failure;
use crate::store::{StoreError, contacts, contacts::ReachRow, outbox};

pub(super) use ledger::Action;
use ledger::{Pending, capacity, refusal};
use wire::Mode;

const REFRESH_AFTER: Duration = Duration::from_secs(300);

#[derive(Default)]
pub(crate) struct ReachRetry {
    deadline: Option<Instant>,
    backoff: Option<Duration>,
    limited: bool,
    refresh_at: Option<Instant>,
    refresh_after: String,
    quarantined: HashSet<String>,
}

impl ReachRetry {
    fn waiting(&self) -> Option<Instant> {
        self.deadline.filter(|at| *at > Instant::now())
    }

    fn defer(&mut self, failure: &Failure) {
        self.limited = matches!(failure, Failure::Net(error) if error.status() == Some(429));
        let retry_after = match failure {
            Failure::Net(error) if self.limited => error.retry_after(),
            _ => None,
        };
        let backoff = self.backoff.unwrap_or(Duration::from_secs(1));
        let wait = retry_after.map_or(backoff, |seconds| {
            Duration::from_secs(seconds.clamp(1, u64::from(u32::MAX)))
        });
        self.deadline = Some(Instant::now() + wait);
        self.backoff = Some((backoff * 2).min(Duration::from_secs(30)));
    }
}

impl Core {
    /// Reach retries never reconnect a healthy mailbox or shorten a Retry-After.
    pub(crate) async fn run_reach(&self) {
        let mut next = None;
        loop {
            tokio::select! {
                () = self.inner.reach_wake.notified() => {},
                () = async {
                    match next {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                } => {},
            }
            next = self.register_reach().await;
        }
    }

    pub(crate) async fn register_reach(&self) -> Option<Instant> {
        let mut retry = self.inner.reach_lock.lock().await;
        if let Some(at) = retry.waiting() {
            return Some(at);
        }
        match self.register_step(&mut retry).await {
            Ok(()) => {
                retry.deadline = None;
                retry.backoff = None;
                retry.limited = false;
                retry.refresh_at
            }
            Err(failure) => {
                retry.defer(&failure);
                retry.deadline
            }
        }
    }

    async fn register_step(&self, retry: &mut ReachRetry) -> Result<(), Failure> {
        let sweeping = retry.refresh_at.is_none_or(|at| at <= Instant::now());
        let rows = self
            .with_session(|session| {
                if !session.net.registered() {
                    return Err(Failure::State);
                }
                session.save(|tx| contacts::adopt_chats(tx))?;
                Ok(contacts::reach_due(
                    session.store.conn(),
                    sweeping,
                    &retry.refresh_after,
                )?)
            })
            .await?;
        for mut row in rows {
            if !sweeping
                && row.dirty == 0
                && row.pending.is_none()
                && row.previous.is_none()
                && retry.quarantined.contains(&row.id)
            {
                continue;
            }
            let result = self.register_grant(&mut row).await;
            let result = match result {
                Err(failure) if refusal(&failure, "selector_taken") => {
                    if let Some(mut current) = self.reach_row(&row.id).await? {
                        self.register_grant(&mut current).await
                    } else {
                        Ok(true)
                    }
                }
                result => result,
            };
            let synchronized = match result {
                Err(failure) if capacity(&failure) || refusal(&failure, "reach_changed") => false,
                result => result?,
            };
            if synchronized {
                retry.quarantined.remove(&row.id);
            } else {
                retry.quarantined.insert(row.id.clone());
            }
            if sweeping && row.id > retry.refresh_after {
                retry.refresh_after = row.id;
            }
        }
        if sweeping {
            retry.refresh_at = Some(Instant::now() + REFRESH_AFTER);
            retry.refresh_after.clear();
        }
        Ok(())
    }

    async fn reach_row(&self, id: &str) -> Result<Option<ReachRow>, Failure> {
        self.with_session(|session| Ok(contacts::reach_by_id(session.store.conn(), id)?))
            .await
    }

    async fn register_grant(&self, row: &mut ReachRow) -> Result<bool, Failure> {
        let slot = self.reach_slot(&row.identity).await?;
        let (mut state, _) = self.reconcile_reach(row, &slot).await?;
        if state.behind(row) {
            return Ok(false);
        }
        if state.generation != 0 && !self.retire_legacy_reach(row, &slot, &state).await? {
            // A verified slot and an unresolved legacy journal are distinct:
            // link still checks the latter, while a hint can be settled.
            self.settle_reach_check(row, &slot, &state).await?;
            return Ok(true);
        }
        if matches!(state.mode, Mode::Ready)
            && !row.cap_limited
            && (row.active || row.previous.is_some())
        {
            let mut pending = Pending {
                generation: state.generation,
                action: Action::Mint { selector: new_id() },
            };
            state = self.start_reach(row, &slot, &mut pending).await?;
        }
        let synchronized = !state.behind(row);
        if synchronized
            && row.previous.is_none()
            && let Mode::Live { ref selector } = state.mode
        {
            self.publish_reach(
                row,
                &slot.net.client.cell().host,
                selector,
                state.generation,
            )
            .await?;
        }
        if synchronized {
            self.settle_reach_check(row, &slot, &state).await?;
        }
        Ok(synchronized)
    }

    async fn settle_reach_check(
        &self,
        row: &ReachRow,
        slot: &wire::Slot,
        state: &wire::State,
    ) -> Result<(), Failure> {
        if row.dirty == 0 {
            return Ok(());
        }
        let usable_grant = (!matches!(state.mode, Mode::Revoked)).then_some(state.generation);
        let changed = self
            .with_session(|session| {
                if !session.owns_active_net(&slot.net) {
                    return Err(Failure::State);
                }
                session
                    .save(|tx| contacts::shared::settle_check(tx, &row.id, row.dirty, usable_grant))
            })
            .await?;
        if changed {
            self.emit(crate::outcome::Event::ChatsChanged);
        }
        Ok(())
    }

    async fn publish_reach(
        &self,
        row: &ReachRow,
        host: &str,
        selector: &str,
        generation: u64,
    ) -> Result<(), Failure> {
        let queued = self
            .with_session(|session| {
                let Some(chat_id) = contacts::unsent_chat(session.store.conn(), &row.id)? else {
                    return Ok(false);
                };
                if contacts::reach_by_id(session.store.conn(), &row.id)?
                    .is_some_and(|current| current.dirty != row.dirty)
                {
                    return Ok(false);
                }
                let token = session.reach_key()?.grant(&row.identity, selector, host);
                let envelope = Envelope::new(
                    new_id(),
                    unix_millis(),
                    Content::Reach {
                        contact_token: token.text(),
                        generation,
                    },
                );
                let payload = envelope.to_bytes().map_err(|_| StoreError::Db)?;
                session.save(|tx| {
                    outbox::queue_message(tx, &chat_id, None, &payload, unix_seconds())?;
                    contacts::set_reach_sent(tx, &row.id)
                })?;
                Ok(true)
            })
            .await?;
        if queued {
            self.inner.wake.notify_one();
        }
        Ok(())
    }
}
