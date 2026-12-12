//! An external commit, applied (docs/guidelines/delivery.md D15, D16, D20;
//! docs/guidelines/keys.md K13; docs/guidelines/cells.md C9): someone who is
//! not yet a member appends one commit at the room's epoch and becomes a
//! member, in the caller's transaction. The caller proved the right to the
//! seat; this checks nothing about the joiner. The steps are a commit's,
//! shared with `commit.rs`: the commit queued for every member, then the
//! joiner's member row, then the epoch moved on and the token rolled.

use rusqlite::{Transaction, params};

use super::commit::{append_tx, roll_tx};
use super::members::{insert_member_tx, member_exists_tx};
use crate::refusal;
use crate::store::outbox::Room;
use crate::store::{StoreError, StoreResult};

/// The member an external commit adds: a mailbox on this cell, or a device
/// on the cell that stated it.
pub enum Joiner {
    Here {
        mailbox_id: i64,
    },
    Elsewhere {
        cell_host: String,
        device_id: String,
    },
}

/// One external commit for `group_id` at `epoch`.
pub struct ExternalJoin<'a> {
    pub group_id: &'a str,
    pub epoch: u64,
    pub commit: &'a [u8],
    /// The joiner's reference in the room: a handle of its own on its cell.
    pub member_ref: &'a str,
    pub joiner: &'a Joiner,
    pub next_token_hash: &'a [u8; 32],
}

/// Applies the external commit. `Gone` when there is no group, `Conflict`
/// when its epoch moved on, `Refused(member_ref)` when the reference is a
/// member's or a key package's. Returns the answer and adds every local
/// mailbox the commit was queued in to `woken`.
pub(crate) fn external_join_tx(
    tx: &Transaction<'_>,
    room: &mut Room,
    join: &ExternalJoin<'_>,
    now: i64,
    woken: &mut Vec<i64>,
) -> StoreResult<(u16, Vec<u8>)> {
    let group = join.group_id;
    let epoch = append_tx(tx, room, (group, join.epoch), join.commit, now, woken)?;
    let sql = "SELECT EXISTS (SELECT 1 FROM key_packages WHERE ref = ?1)";
    let package: bool = tx.query_row(sql, [join.member_ref], |row| row.get(0))?;
    if package || member_exists_tx(tx, group, join.member_ref)? {
        return Err(StoreError::Refused(refusal::MEMBER_REF));
    }
    match join.joiner {
        Joiner::Here { mailbox_id } => {
            insert_member_tx(tx, group, join.member_ref, Some(*mailbox_id), None, None)?;
        }
        Joiner::Elsewhere {
            cell_host,
            device_id,
        } => {
            insert_member_tx(tx, group, join.member_ref, None, None, Some(cell_host))?;
            let sql = "UPDATE group_members SET device_id = ?3 \
                       WHERE group_id = ?1 AND member_ref = ?2";
            tx.execute(sql, params![group, join.member_ref, device_id])?;
        }
    }
    roll_tx(tx, group, epoch, join.next_token_hash)
}
