//! Project an authenticated home-cell observation into local encrypted
//! state (docs/guidelines/keys.md K3; envelopes.md E2). Only local policy
//! and own-group hints distinguish a block from a removal.

use crate::engine::Core;
use crate::session::Failure;
use crate::store::{StoreError, contacts, contacts::ReachRow};

use super::ledger::Action;
use super::wire::State;

impl Core {
    pub(super) async fn observe_reach(
        &self,
        row: &mut ReachRow,
        state: &State,
        settled: bool,
        action: Option<&Action>,
    ) -> Result<(), Failure> {
        let (current, changed, queued, requests_changed) = self
            .with_session(|session| {
                session.save(|tx| {
                    let current = contacts::reach_by_id(tx, &row.id)?.ok_or(StoreError::Db)?;
                    if state.generation == 0
                        || (state.behind(&current) && !action.is_some_and(Action::restrictive))
                    {
                        if settled {
                            contacts::pending(tx, &row.id, None)?;
                        }
                        return Ok((current, false, false, false));
                    }
                    let (blocked, removed) = state.restriction(&current, action);
                    let restriction_generation = if blocked || removed {
                        state.generation
                    } else {
                        0
                    };
                    let projection_changed = (blocked, removed, restriction_generation)
                        != (
                            current.blocked,
                            current.removed,
                            current.restriction_generation,
                        );
                    if !settled && current.generation == state.generation && !projection_changed {
                        return Ok((current, false, false, false));
                    }
                    let report = action.is_some_and(|action| {
                        action.restrictive() || matches!(action, Action::Unblock)
                    }) && (projection_changed
                        || current.generation != state.generation);
                    contacts::observe_grant(
                        tx,
                        &row.id,
                        state.generation,
                        blocked,
                        removed,
                        settled,
                    )?;
                    let saved = contacts::reach_by_id(tx, &row.id)?.ok_or(StoreError::Db)?;
                    let changed =
                        saved.blocked != current.blocked || saved.removed != current.removed;
                    let queued = report
                        && (saved.blocked, saved.removed, saved.restriction_generation)
                            == (blocked, removed, restriction_generation)
                        && crate::own::contact_restriction(
                            tx,
                            &row.identity,
                            blocked,
                            removed,
                            state.generation,
                        )?;
                    let requests_changed = (saved.blocked || saved.removed)
                        && crate::store::requests::delete_by_identity(tx, &row.identity)?;
                    Ok((saved, changed, queued, requests_changed))
                })
            })
            .await?;
        // Preserve the caller's read/clear ticket even if a newer hint
        // arrived while HTTPS was in flight.
        row.blocked = current.blocked;
        row.removed = current.removed;
        row.generation = current.generation;
        row.restriction_generation = current.restriction_generation;
        if changed {
            self.emit(crate::outcome::Event::ChatsChanged);
        }
        if requests_changed {
            self.emit(crate::outcome::Event::RequestsChanged);
        }
        if queued {
            self.inner.wake.notify_one();
        }
        Ok(())
    }
}
