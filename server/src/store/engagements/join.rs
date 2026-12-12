//! Taking a seat (docs/guidelines/keys.md K13; docs/guidelines/delivery.md
//! D15, D16): the invite checked open for the secret that was proved and
//! for the joiner's account, the external commit applied at the room's
//! epoch, and the invite closed, in the caller's transaction.

use rusqlite::{OptionalExtension, Transaction, params};

use super::close_tx;
use crate::refusal;
use crate::store::groups::{ExternalJoin, Joiner, external_join_tx};
use crate::store::outbox::Room;
use crate::store::{StoreError, StoreResult, require_live_device};

/// The seat a joiner proved: its selector and the secret's hash.
pub struct SeatProof {
    pub selector: String,
    pub secret_hash: [u8; 32],
}

/// An external commit that takes a seat, checked by the caller.
pub struct JoinInput {
    /// The joiner's account: the seat's recipient, if it has one.
    pub identity_key: [u8; 32],
    /// The device that signed, when it is on this cell: fenced as every
    /// signed write is.
    pub device_id: Option<String>,
    pub epoch: u64,
    pub commit: Vec<u8>,
    pub member_ref: String,
    pub joiner: Joiner,
    pub next_token_hash: [u8; 32],
}

/// A taken seat: the answer, as a commit's, and the local mailboxes the
/// commit was queued in.
pub struct Joined {
    pub body: Vec<u8>,
    pub woken: Vec<i64>,
}

pub(super) fn join_tx(
    tx: &Transaction<'_>,
    room: &mut Room,
    seat: &SeatProof,
    join: &JoinInput,
    now: i64,
) -> StoreResult<Joined> {
    if let Some(device_id) = &join.device_id {
        require_live_device(tx, device_id, now)?;
    }
    let sql = "SELECT group_id, recipient FROM engagements \
               WHERE selector = ?1 AND secret_hash = ?2 \
               AND ended_at IS NULL AND expires_at > ?3";
    let values = params![seat.selector, seat.secret_hash, now];
    let found = tx.query_row(sql, values, |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Option<[u8; 32]>>(1)?))
    });
    let gone = StoreError::Refused(refusal::ENGAGEMENT_GONE);
    let (group_id, recipient) = found.optional()?.ok_or(gone)?;
    if recipient.is_some_and(|key| key != join.identity_key) {
        return Err(StoreError::Refused(refusal::NOT_RECIPIENT));
    }
    let external = ExternalJoin {
        group_id: &group_id,
        epoch: join.epoch,
        commit: &join.commit,
        member_ref: &join.member_ref,
        joiner: &join.joiner,
        next_token_hash: &join.next_token_hash,
    };
    let mut woken = Vec::new();
    let applied = external_join_tx(tx, room, &external, now, &mut woken);
    // A room the sweeper deleted took its invite with it.
    let (_, body) = applied.map_err(|error| match error {
        StoreError::Gone => StoreError::Refused(refusal::ENGAGEMENT_GONE),
        other => other,
    })?;
    close_tx(tx, &seat.selector, now)?;
    Ok(Joined { body, woken })
}

/// The joiner's reference in a room homed elsewhere, as a welcome handed
/// to this cell would have recorded it (docs/guidelines/cells.md C9).
pub(super) fn joined_elsewhere_tx(
    tx: &Transaction<'_>,
    group_id: &str,
    member_ref: &str,
    mailbox_id: i64,
) -> StoreResult<()> {
    let sql = "INSERT OR REPLACE INTO handed_members (group_id, member_ref, mailbox_id) \
               VALUES (?1, ?2, ?3)";
    tx.execute(sql, params![group_id, member_ref, mailbox_id])?;
    Ok(())
}
