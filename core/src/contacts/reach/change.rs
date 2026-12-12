//! User changes to the shared grant and the F1 migration gate
//! (docs/guidelines/keys.md K1, K3; ARCHITECTURE.md D5).

use crate::engine::Core;
use crate::net::NetError;
use crate::outcome::ContactChange;
use crate::session::Failure;
use crate::store::{contacts, contacts::ReachRow};

use super::ledger::{Action, Pending, capacity};
use super::wire::Mode;

impl Core {
    pub(in crate::contacts) async fn change_contact(
        &self,
        id: &str,
        action: Action,
    ) -> ContactChange {
        let mut retry = self.inner.reach_lock.lock().await;
        if retry.limited && retry.waiting().is_some() {
            return ContactChange::RateLimited;
        }
        match self.try_change_contact(id, action).await {
            Err(failure) if capacity(&failure) => ContactChange::Failed,
            Ok(outcome) => outcome,
            Err(failure) => {
                retry.defer(&failure);
                self.inner.reach_wake.notify_one();
                match failure {
                    Failure::Net(NetError::Unreachable) => ContactChange::Unreachable,
                    Failure::Net(error) if error.status() == Some(429) => {
                        ContactChange::RateLimited
                    }
                    _ => ContactChange::Failed,
                }
            }
        }
    }

    async fn try_change_contact(&self, id: &str, action: Action) -> Result<ContactChange, Failure> {
        let Some(mut row) = self.reach_row(id).await? else {
            return Ok(ContactChange::NotFound);
        };
        let seen_generation = row.generation;
        let saw_block = row.blocked && row.restriction_generation == seen_generation;
        let was_removed = row.removed;
        if was_removed && !action.restrictive() {
            return Ok(ContactChange::NotFound);
        }
        let slot = self.reach_slot(&row.identity).await?;
        let (mut state, resumed) = self.reconcile_reach(&mut row, &slot).await?;
        if row.removed && matches!(action, Action::Block | Action::Unblock) {
            return Ok(ContactChange::NotFound);
        }
        if matches!(action, Action::Unblock) {
            if state.behind(&row) {
                return Ok(ContactChange::Failed);
            }
            if matches!(state.mode, Mode::Revoked)
                && (!saw_block
                    || state.generation != seen_generation
                    || !self.may_reopen(&row, state.generation).await?)
            {
                // This tap did not see the newer revoke, or a same-version
                // removal was confirmed. It is not authorization to reopen.
                return Ok(ContactChange::Failed);
            }
            if matches!(state.mode, Mode::Revoked)
                && !self.retire_legacy_reach(&mut row, &slot, &state).await?
            {
                return Ok(ContactChange::Failed);
            }
        }
        let already_done = match action {
            Action::Block => matches!(state.mode, Mode::Revoked) && row.blocked,
            Action::Remove => matches!(state.mode, Mode::Revoked) && row.removed,
            Action::Unblock => !matches!(state.mode, Mode::Revoked),
            Action::Mint { .. } => false,
        };
        let resumed_same = resumed
            .is_some_and(|prior| std::mem::discriminant(&prior) == std::mem::discriminant(&action));
        if already_done {
            if action.restrictive() && !self.retire_legacy_reach(&mut row, &slot, &state).await? {
                return Ok(ContactChange::Failed);
            }
            return Ok(if was_removed && !resumed_same {
                ContactChange::NotFound
            } else {
                ContactChange::Done
            });
        }
        if resumed_same {
            return Ok(ContactChange::Failed);
        }
        let mut pending = Pending {
            generation: state.generation,
            action,
        };
        state = self.start_reach(&mut row, &slot, &mut pending).await?;
        let outcome = match pending.action {
            Action::Block if row.removed => ContactChange::NotFound,
            Action::Block if row.blocked && matches!(state.mode, Mode::Revoked) => {
                ContactChange::Done
            }
            Action::Remove if row.removed && matches!(state.mode, Mode::Revoked) => {
                ContactChange::Done
            }
            Action::Unblock if !state.behind(&row) && !matches!(state.mode, Mode::Revoked) => {
                ContactChange::Done
            }
            _ => ContactChange::Failed,
        };
        if matches!(outcome, ContactChange::Done)
            && !self.retire_legacy_reach(&mut row, &slot, &state).await?
        {
            return Ok(ContactChange::Failed);
        }
        Ok(outcome)
    }

    pub(super) async fn may_reopen(
        &self,
        row: &ReachRow,
        generation: u64,
    ) -> Result<bool, Failure> {
        Ok(self.reach_row(&row.id).await?.is_some_and(|current| {
            current.generation == generation
                && current.restriction_generation == generation
                && current.blocked
                && !current.removed
                && current.removal_hint != Some(generation)
        }))
    }

    /// An F1 device must settle its original selectors and tombstones before
    /// another device can take part. Ordinary new slots can race safely.
    pub(crate) async fn reach_ready_for_link(&self) -> bool {
        if matches!(self.reach_link_clean().await, Ok(true)) {
            return true;
        }
        self.register_reach().await;
        self.inner.reach_wake.notify_one();
        matches!(self.reach_link_clean().await, Ok(true))
    }

    async fn reach_link_clean(&self) -> Result<bool, Failure> {
        self.with_session(|session| {
            if !session.net.registered() {
                return Err(Failure::State);
            }
            Ok(!contacts::has_unbound(session.store.conn())?)
        })
        .await
    }
}
