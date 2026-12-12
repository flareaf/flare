//! The steps of a pairing, each checked and written in the caller's transaction (docs/guidelines/agents.md A2, A5, A6).
//!
//! The device that answered decides, on one cell or two: for a sponsor
//! homed on another cell, `answered_by` and the decision's device are the
//! addresses that cell stated.

use rusqlite::{ToSql, Transaction};

use super::{Approval, PairingOutcome, PairingRow, decided, get};
use crate::api::delivery::agents::PairingState;
use crate::store::StoreResult;

/// A step on a live pairing: `Unknown`, `Ended` past `expires_at` or once
/// decided, else what `check` says of the row. On `Done` it runs `set`
/// with `values`, the id first as `?1`; otherwise it writes nothing.
pub(super) fn step_tx(
    tx: &Transaction<'_>,
    id: &str,
    now: i64,
    check: impl FnOnce(&PairingRow) -> PairingOutcome,
    set: &str,
    values: &[&dyn ToSql],
) -> StoreResult<PairingOutcome> {
    let outcome = match get(tx, "pairing_id = ?1", [id])? {
        None => PairingOutcome::Unknown,
        Some(row) if row.expires_at <= now || decided(row.state) => PairingOutcome::Ended,
        Some(row) => check(&row),
    };
    if outcome == PairingOutcome::Done {
        let sql = format!("UPDATE pairings SET {set} WHERE pairing_id = ?1");
        tx.execute(&sql, values)?;
    }
    Ok(outcome)
}

/// What a check answers: `Done`, or `WrongState`.
fn done_if(ok: bool) -> PairingOutcome {
    if ok {
        PairingOutcome::Done
    } else {
        PairingOutcome::WrongState
    }
}

/// The check of a step that moves a pairing on from `state`.
pub(super) fn from(state: PairingState) -> impl FnOnce(&PairingRow) -> PairingOutcome {
    move |row| done_if(row.state == state)
}

/// The pairing's half of an approval, and nothing of an agent: `detailed`,
/// answered by `by_device`, for the key the host proved.
pub(crate) fn approve_tx(
    tx: &Transaction<'_>,
    id: &str,
    approval: &Approval,
    now: i64,
) -> StoreResult<PairingOutcome> {
    let check = |row: &PairingRow| {
        let answerer = row.answered_by.as_deref() == Some(approval.by_device.as_str());
        if row.state != PairingState::Detailed || !answerer {
            PairingOutcome::WrongState
        } else if row.agent_key != Some(approval.agent_key) {
            PairingOutcome::OtherKey
        } else {
            PairingOutcome::Done
        }
    };
    let set = "state = 'approved', agent_id = ?2, reply = ?3, token_once = ?4, \
               code_selector = NULL";
    let token = &approval.token;
    let values: [&dyn ToSql; 4] = [&id, &approval.agent_id, &approval.reply, token];
    step_tx(tx, id, now, check, set, &values)
}

/// The same checks without the key, from `answered` or `detailed`: the
/// pairing is refused and its code freed.
pub(crate) fn refuse_tx(
    tx: &Transaction<'_>,
    id: &str,
    by_device: &str,
    now: i64,
) -> StoreResult<PairingOutcome> {
    let check = |row: &PairingRow| {
        let stage_ok = matches!(row.state, PairingState::Answered | PairingState::Detailed);
        done_if(stage_ok && row.answered_by.as_deref() == Some(by_device))
    };
    let set = "state = 'refused', code_selector = NULL";
    step_tx(tx, id, now, check, set, &[&id])
}
