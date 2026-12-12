//! The home-cell grant's signed wire protocol and durable reconciliation
//! (docs/guidelines/keys.md K1, K3; docs/guidelines/envelopes.md E2).

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::engine::Core;
use crate::session::Failure;
use crate::store::{contacts, contacts::ReachRow};

use super::wire::{Mode, Previous, Put, Slot, State};

// The journal is local, not the request body: the cell cannot tell a block
// from a removal, even when replaying an interrupted write.
#[derive(Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub(in crate::contacts) enum Action {
    Mint { selector: String },
    Block,
    Remove,
    Unblock,
}

impl Action {
    pub(super) fn restrictive(&self) -> bool {
        matches!(self, Self::Block | Self::Remove)
    }
}

#[derive(Deserialize, Serialize)]
pub(super) struct Pending {
    pub generation: u64,
    #[serde(flatten)]
    pub action: Action,
}

impl Pending {
    fn revoked_at_next(&self, state: &State) -> bool {
        self.action.restrictive()
            && self.generation.checked_add(1) == Some(state.generation)
            && matches!(state.mode, Mode::Revoked)
    }

    fn retry_at(&self, state: &State) -> bool {
        self.action.restrictive()
            && state.generation > self.generation
            && !self.revoked_at_next(state)
    }
}

impl State {
    pub(super) fn behind(&self, row: &ReachRow) -> bool {
        self.generation < row.generation
            || (!matches!(self.mode, Mode::Revoked)
                && (row.blocked || row.removed)
                && (row.restriction_generation == 0
                    || self.generation == row.restriction_generation))
    }

    pub(super) fn restriction(&self, row: &ReachRow, action: Option<&Action>) -> (bool, bool) {
        let revoked = matches!(self.mode, Mode::Revoked);
        let removed = revoked
            && (matches!(action, Some(Action::Remove))
                || (row.removed && row.restriction_generation == self.generation)
                || row.removal_hint == Some(self.generation));
        (revoked && !removed, removed)
    }
}

pub(super) fn refusal(failure: &Failure, code: &str) -> bool {
    matches!(failure, Failure::Net(error) if error.is(409, code))
}

pub(super) fn capacity(failure: &Failure) -> bool {
    matches!(failure, Failure::Net(error) if error.is(422, "reach_capacity"))
}

fn previous(row: &ReachRow) -> Result<Option<Previous<'_>>, Failure> {
    row.previous
        .as_deref()
        .map(|selector| {
            Ok(Previous {
                selector,
                secret_hash: row.previous_hash.as_deref().ok_or(Failure::Store)?,
            })
        })
        .transpose()
}

fn legacy_restriction(row: &ReachRow, pending: Option<&Action>) -> Option<Action> {
    if row.generation != 0 {
        return None;
    }
    if row.removed
        || (row.previous.is_some() || row.blocked) && matches!(pending, Some(Action::Remove))
    {
        return Some(Action::Remove);
    }
    (row.blocked || row.previous.is_some() && matches!(pending, Some(Action::Block)))
        .then_some(Action::Block)
}

impl Core {
    pub(super) async fn reach_slot(&self, peer: &[u8; 32]) -> Result<Slot, Failure> {
        self.with_session(|session| {
            let slot = session.reach_key()?.slot(peer);
            Ok(Slot {
                net: Arc::clone(&session.net),
                path: format!("/v1/contact-reach/{slot}"),
            })
        })
        .await
    }

    async fn submit_grant(
        &self,
        row: &ReachRow,
        slot: &Slot,
        pending: &Pending,
    ) -> Result<State, Failure> {
        let generation = pending.generation;
        let previous = if generation == 0 {
            previous(row)?
        } else {
            None
        };
        slot.put(&match &pending.action {
            Action::Mint { selector } => Put::Mint {
                generation,
                selector,
                secret_hash: self
                    .with_session(|session| {
                        Ok(session
                            .reach_key()?
                            .grant(&row.identity, selector, &slot.net.client.cell().host)
                            .secret_hash())
                    })
                    .await?,
                previous,
            },
            Action::Block | Action::Remove => Put::Revoke {
                generation,
                previous,
            },
            Action::Unblock => Put::Reopen { generation },
        })
        .await
    }

    async fn clear_legacy_reach(&self, row: &mut ReachRow) -> Result<(), Failure> {
        let Some(selector) = row.previous.as_deref() else {
            return Ok(());
        };
        self.with_session(|session| {
            contacts::retire_legacy(session.store.conn(), &row.id, selector)?;
            Ok(())
        })
        .await?;
        row.previous = None;
        row.previous_hash = None;
        Ok(())
    }

    pub(super) async fn retire_legacy_reach(
        &self,
        row: &mut ReachRow,
        slot: &Slot,
        state: &State,
    ) -> Result<bool, Failure> {
        if state.generation == 0 {
            return Ok(row.previous.is_none());
        }
        let Some(previous) = previous(row)? else {
            return Ok(true);
        };
        let result = slot
            .put(&Put::RetireLegacy {
                generation: state.generation,
                previous,
            })
            .await;
        match result {
            Ok(_) => {
                self.clear_legacy_reach(row).await?;
                Ok(true)
            }
            // A racing generation or a different bound F1 selector cannot
            // prove retirement. Keep the selector and try on a later scan.
            Err(failure) if refusal(&failure, "reach_changed") => Ok(false),
            Err(failure) => Err(failure),
        }
    }

    async fn finish_reach(
        &self,
        row: &mut ReachRow,
        slot: &Slot,
        pending: &mut Pending,
    ) -> Result<State, Failure> {
        if matches!(pending.action, Action::Unblock)
            && !self.may_reopen(row, pending.generation).await?
        {
            let state = slot.read().await?;
            self.settle_observed(row, &state, pending).await?;
            return Ok(state);
        }
        let mut retried = false;
        loop {
            match self.submit_grant(row, slot, pending).await {
                Ok(state) => {
                    self.observe_reach(row, &state, true, Some(&pending.action))
                        .await?;
                    if pending.generation == 0 {
                        self.clear_legacy_reach(row).await?;
                    }
                    return Ok(state);
                }
                Err(failure) if refusal(&failure, "reach_changed") => {
                    let state = slot.read().await?;
                    if state.generation <= pending.generation {
                        return Err(failure);
                    }
                    if pending.retry_at(&state) {
                        // A racing reopen is not permission to lose the
                        // restrictive intent. Only restrictive writes rebase.
                        if retried {
                            return Err(failure);
                        }
                        retried = true;
                        pending.generation = state.generation;
                        self.journal_reach(&row.id, pending).await?;
                        continue;
                    }
                    self.settle_observed(row, &state, pending).await?;
                    return Ok(state);
                }
                Err(failure) if refusal(&failure, "selector_taken") => {
                    self.save_pending(&row.id, None).await?;
                    return Err(failure);
                }
                Err(failure) if capacity(&failure) => {
                    self.with_session(|session| {
                        contacts::mark_reach_capacity(session.store.conn(), &row.id)?;
                        Ok(())
                    })
                    .await?;
                    return Err(failure);
                }
                Err(failure) => return Err(failure),
            }
        }
    }

    async fn settle_observed(
        &self,
        row: &mut ReachRow,
        state: &State,
        pending: &Pending,
    ) -> Result<(), Failure> {
        // Every accepted revoke advances one generation. A signed read of
        // that next revocation settles an ambiguous response; a later state
        // does not inherit this action without another CAS.
        let applied = pending.revoked_at_next(state)
            || (matches!(pending.action, Action::Unblock)
                && pending.generation.checked_add(1) == Some(state.generation)
                && matches!(state.mode, Mode::Ready));
        let action = applied.then_some(&pending.action);
        self.observe_reach(row, state, true, action).await
    }

    pub(super) async fn start_reach(
        &self,
        row: &mut ReachRow,
        slot: &Slot,
        pending: &mut Pending,
    ) -> Result<State, Failure> {
        self.journal_reach(&row.id, pending).await?;
        self.finish_reach(row, slot, pending).await
    }

    async fn journal_reach(&self, id: &str, pending: &Pending) -> Result<(), Failure> {
        let json = serde_json::to_string(pending).map_err(|_| Failure::Store)?;
        self.save_pending(id, Some(&json)).await?;
        self.inner.reach_wake.notify_one();
        Ok(())
    }

    async fn save_pending(&self, id: &str, pending: Option<&str>) -> Result<(), Failure> {
        self.with_session(|session| {
            contacts::pending(session.store.conn(), id, pending)?;
            Ok(())
        })
        .await
    }

    pub(super) async fn reconcile_reach(
        &self,
        row: &mut ReachRow,
        slot: &Slot,
    ) -> Result<(State, Option<Action>), Failure> {
        let state = slot.read().await?;
        let pending = row
            .pending
            .take()
            .as_deref()
            .map(serde_json::from_str::<Pending>)
            .transpose()
            .map_err(|_| Failure::Store)?;
        if let Some(action) = legacy_restriction(row, pending.as_ref().map(|p| &p.action)) {
            if row.cap_limited && state.generation == 0 {
                return Ok((state, None));
            }
            if let Some(pending) = pending.as_ref()
                && pending.revoked_at_next(&state)
                && std::mem::discriminant(&pending.action) == std::mem::discriminant(&action)
            {
                self.settle_observed(row, &state, pending).await?;
                return Ok((state, Some(action)));
            }
            let mut pending = Pending {
                generation: state.generation,
                action,
            };
            let state = self.start_reach(row, slot, &mut pending).await?;
            return Ok((state, Some(pending.action)));
        }
        let Some(mut pending) = pending else {
            self.observe_reach(row, &state, false, None).await?;
            return Ok((state, None));
        };
        if pending.action.restrictive() && state.generation < pending.generation {
            return Ok((state, Some(pending.action)));
        }
        if pending.retry_at(&state) {
            pending.generation = state.generation;
            let state = self.start_reach(row, slot, &mut pending).await?;
            return Ok((state, Some(pending.action)));
        }
        let allowed = match pending.action {
            Action::Unblock => matches!(state.mode, Mode::Revoked),
            Action::Mint { .. } => matches!(state.mode, Mode::Ready) && !state.behind(row),
            Action::Block | Action::Remove => true,
        };
        if allowed && state.generation == pending.generation {
            let state = self.finish_reach(row, slot, &mut pending).await?;
            return Ok((state, Some(pending.action)));
        }
        self.settle_observed(row, &state, &pending).await?;
        Ok((state, Some(pending.action)))
    }
}
