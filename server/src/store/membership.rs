//! A device's own delivery reference (docs/guidelines/cells.md C2, C11;
//! docs/guidelines/delivery.md D9, D15): read the live mailbox mapping, not
//! the key package claim that was consumed when the device joined.

use async_trait::async_trait;
use rusqlite::params;

use super::{SqliteStore, StoreResult};
use crate::address::GroupId;

#[async_trait]
pub trait MembershipStore: Send + Sync {
    /// The mailbox's reference only when it has exactly one live row, for a
    /// device neither removed nor past its credential's end at `now`. Use
    /// handed membership on the mailbox's home for a group homed elsewhere.
    async fn self_reference(
        &self,
        group: GroupId,
        device_id: String,
        mailbox_id: i64,
        local_group: bool,
        now: i64,
    ) -> StoreResult<Option<String>>;
}

#[async_trait]
impl MembershipStore for SqliteStore {
    async fn self_reference(
        &self,
        group: GroupId,
        device_id: String,
        mailbox_id: i64,
        local_group: bool,
        now: i64,
    ) -> StoreResult<Option<String>> {
        self.read(move |conn| {
            let sql = if local_group {
                "SELECT g.member_ref FROM group_members g
                 JOIN mailboxes m ON m.mailbox_id = g.mailbox_id
                 JOIN devices d ON d.device_id = m.device_id
                 WHERE g.group_id = ?1 AND g.mailbox_id = ?2 AND d.device_id = ?3
                 AND d.removed_at IS NULL AND (d.not_after IS NULL OR d.not_after > ?4)
                 AND g.left_at IS NULL AND g.agent_revoked_at IS NULL LIMIT 2"
            } else {
                "SELECT g.member_ref FROM handed_members g
                 JOIN mailboxes m ON m.mailbox_id = g.mailbox_id
                 JOIN devices d ON d.device_id = m.device_id
                 WHERE g.group_id = ?1 AND g.mailbox_id = ?2 AND d.device_id = ?3
                 AND d.removed_at IS NULL AND (d.not_after IS NULL OR d.not_after > ?4) LIMIT 2"
            };
            let mut statement = conn.prepare(sql)?;
            let mut rows =
                statement.query(params![group.to_string(), mailbox_id, device_id, now])?;
            let Some(first) = rows.next()? else {
                return Ok(None);
            };
            let member_ref = first.get(0)?;
            Ok(rows.next()?.is_none().then_some(member_ref))
        })
        .await
    }
}
