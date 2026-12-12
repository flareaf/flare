//! A group, its first member and its retriable creation
//! (docs/guidelines/delivery.md D17; ARCHITECTURE.md §5, §7). The creation
//! ledger and the group live in one transaction; the ledger ends with the
//! group. It keeps a device-scoped tag, never the device.

use rusqlite::{OptionalExtension, Transaction, params};
use sha2::{Digest, Sha256};

use super::members::insert_member_tx;
use super::{FirstMember, GroupCreation};
use crate::address::DeviceId;
use crate::auth::tokens::ct_eq;
use crate::store::{StoreError, StoreResult};

pub(super) fn insert_group_tx(
    tx: &Transaction<'_>,
    group_id: &str,
    token_hash: &[u8; 32],
    member_ref: &str,
    mailbox_id: i64,
) -> StoreResult<()> {
    let sql = "SELECT EXISTS (SELECT 1 FROM key_packages WHERE ref = ?1)";
    if tx.query_row(sql, [member_ref], |row| row.get(0))? {
        return Err(StoreError::Conflict);
    }
    let sql = "INSERT INTO groups (group_id, epoch, token_hash) VALUES (?1, 0, ?2)";
    tx.execute(sql, params![group_id, token_hash])?;
    insert_member_tx(tx, group_id, member_ref, Some(mailbox_id), None, None)
}

/// The key a creation is kept under: SHA-256 of a domain label, the
/// device id, a separator and the creation key. Neither input is kept, so
/// the row does not name the device that opened the group (§7).
fn creation_tag(device_id: &str, key: &[u8; 32]) -> [u8; 32] {
    let mut tag = Sha256::new();
    tag.update(b"flare group creation v1\0");
    tag.update(device_id.as_bytes());
    tag.update([0]);
    tag.update(key);
    tag.finalize().into()
}

pub(super) fn create_once_tx(
    tx: &Transaction<'_>,
    device_id: &DeviceId,
    key: &[u8; 32],
    group: &FirstMember,
    now: i64,
) -> StoreResult<GroupCreation> {
    // Hash the decoded, fixed-size token hash followed by the validated
    // reference. JSON field order and whitespace cannot change a replay.
    let mut digest = Sha256::new();
    digest.update(group.token_hash);
    digest.update(group.member_ref.as_bytes());
    let digest: [u8; 32] = digest.finalize().into();
    let device = device_id.to_string();
    crate::store::require_live_device(tx, &device, now)?;
    let tag = creation_tag(&device, key);
    let sql = "SELECT body_digest, group_id FROM group_creations WHERE creation_tag = ?1";
    let previous = tx
        .query_row(sql, [tag], |row| {
            Ok((row.get::<_, [u8; 32]>(0)?, row.get(1)?))
        })
        .optional()?;
    if let Some((previous, group_id)) = previous {
        return Ok(if ct_eq(&digest, &previous) {
            GroupCreation::Replay(group_id)
        } else {
            GroupCreation::DifferentBody
        });
    }

    let group_id = group.group_id.to_string();
    let (token_hash, member_ref) = (&group.token_hash, group.member_ref.as_str());
    insert_group_tx(tx, &group_id, token_hash, member_ref, group.mailbox_id)?;
    let sql = "INSERT INTO group_creations (creation_tag, body_digest, group_id) \
               VALUES (?1, ?2, ?3)";
    tx.execute(sql, params![tag, digest, group_id])?;
    Ok(GroupCreation::First(group_id))
}
