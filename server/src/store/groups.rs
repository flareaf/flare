//! Delivery groups (docs/guidelines/delivery.md D1, D8, D15, D16, D17, D20;
//! ARCHITECTURE.md D14, §5): an id, an epoch, the hash of the delivery
//! token for that epoch and the one before, and the mailboxes to fan out
//! to. A commit is one transaction: the epoch is checked and bumped, the
//! commit and its welcomes are queued, members join and leave and the token
//! rolls, or none of it happens; an external commit (`join`) is the same
//! steps with one member joining. A send is one too: an item in every
//! member's mailbox and the answer kept for its retry. A member is a
//! key-package reference and a mailbox; nothing here says who it is.

mod commit;
mod creation;
mod ended;
mod join;
mod members;

use async_trait::async_trait;
use rusqlite::{OptionalExtension, Transaction, params};

use self::commit::{commit_tx, epoch_from};
use self::creation::{create_once_tx, insert_group_tx};
pub(crate) use self::join::external_join_tx;
pub use self::join::{ExternalJoin, Joiner};
pub(crate) use self::members::deliver_tx;
pub(crate) use self::members::resolve_ref_tx;
use super::idempotency::{Replay, once_tx};
use super::outbox::Room;
use super::{SqliteStore, StoreResult};
use crate::address::{DeviceId, GroupId};
use crate::api::delivery::mailbox::ItemKind;
use crate::delivery_metrics::DeliveryCount;

/// The most members a group has, counted by key-package reference (D20):
/// every send writes one row per member mailbox in one transaction.
pub const MAX_MEMBERS: i64 = 1000;

/// A group as the server holds it.
pub struct GroupRow {
    /// The epoch the next commit must end.
    pub epoch: u64,
    /// SHA-256 of the delivery token for that epoch.
    pub token_hash: [u8; 32],
    /// The same for the epoch before it; none before the first commit.
    pub prev_token_hash: Option<[u8; 32]>,
}

/// One commit, checked by the caller: every message is within the size a
/// message may be, and no reference is named twice.
pub struct CommitInput {
    pub group_id: GroupId,
    /// The epoch this commit ends.
    pub epoch: u64,
    pub commit: Vec<u8>,
    /// Each welcome: its key-package references on this cell, and its bytes.
    pub welcomes: Vec<(Vec<String>, Vec<u8>)>,
    /// Each welcome's references on one peer: the peer's host, those
    /// references, and the welcome's bytes, handed off once to that peer.
    pub handed: Vec<(String, Vec<String>, Vec<u8>)>,
    /// The references of the members this commit removes.
    pub removed: Vec<String>,
    pub next_token_hash: [u8; 32],
    /// Where the answer is kept for a retry (D17).
    pub scope: String,
    pub key: String,
}

/// The answer to a commit, and the mailboxes it queued something in: none
/// for a retry, which queued nothing.
pub struct Committed {
    pub status: u16,
    pub body: Vec<u8>,
    pub mailboxes: Vec<i64>,
}

/// A group to open at epoch 0 with its first member.
pub struct FirstMember {
    pub group_id: GroupId,
    pub token_hash: [u8; 32],
    pub member_ref: String,
    pub mailbox_id: i64,
}

/// Whether a device's creation key is new, replayed, or already used for
/// another body. The stored answer always names epoch 0.
pub enum GroupCreation {
    First(String),
    Replay(String),
    DifferentBody,
}

#[async_trait]
pub trait GroupStore: Send + Sync {
    /// Makes the group at epoch 0 with its first member. `Conflict` when
    /// `member_ref` is a key package's reference: the creator's is a handle
    /// of its own, which no claim hands out.
    async fn group_create(
        &self,
        group_id: GroupId,
        token_hash: [u8; 32],
        member_ref: String,
        mailbox_id: i64,
    ) -> StoreResult<()>;

    /// Makes a group and records the answer in the same transaction, or
    /// replays the answer under this verified device's key. The device must
    /// be live at `now`, the cell's clock.
    async fn group_create_once(
        &self,
        device_id: DeviceId,
        key: [u8; 32],
        group: FirstMember,
        now: i64,
    ) -> StoreResult<GroupCreation>;

    async fn group_get(&self, group_id: GroupId) -> StoreResult<Option<GroupRow>>;

    /// Accepts the commit for the group's current epoch, or returns the
    /// answer kept under its key and changes nothing. `Conflict` when the
    /// epoch has moved on. `Gone` when there is no such group. `NotFound`
    /// when a welcome names a reference that cannot be used (one with no
    /// row for a device the cell still has, one nobody claimed, one a
    /// welcome used up (K11), or one that is already a member), or a
    /// removal names one that is no member. `Full` when the group would
    /// have more than `MAX_MEMBERS`. Any error leaves everything as it was.
    async fn group_commit(&self, input: CommitInput, now: i64) -> StoreResult<Committed>;

    /// Whether a commit added this agent to the group and none removed it.
    async fn group_has_agent(&self, group_id: GroupId, agent_id: String) -> StoreResult<bool>;

    /// Whether the group has a member of `cell_host` under one of
    /// `member_refs`, whose device that cell reported as `agent_id`, and
    /// that its cell has reported neither revoked nor left.
    async fn group_has_member_from(
        &self,
        group_id: GroupId,
        member_refs: Vec<String>,
        cell_host: String,
        agent_id: String,
    ) -> StoreResult<bool>;

    /// Queues `bytes` once in the mailbox of every member of the group on
    /// this cell and hands it to the cells of the others, or does nothing
    /// when `(scope, key)` has an answer already (D8). Returns the local
    /// mailboxes it queued in: none for a retry.
    async fn fan_out(
        &self,
        group_id: String,
        kind: ItemKind,
        bytes: Vec<u8>,
        scope: String,
        key: String,
        now: i64,
    ) -> StoreResult<Vec<i64>>;

    /// Deletes every group none of whose member rows has been a live device
    /// since `at`'s first time, with its member rows and the answers kept
    /// under each of `scopes` followed by its id, and returns how many
    /// groups went. A member on another cell counts as live until its cell
    /// reports it left; the cells of its members are told at `at`'s second
    /// time that they left, so they forget the group.
    async fn groups_ended(
        &self,
        scopes: &'static [&'static str],
        at: (i64, i64),
    ) -> StoreResult<u64>;
}

#[async_trait]
impl GroupStore for SqliteStore {
    async fn group_create(
        &self,
        group_id: GroupId,
        token_hash: [u8; 32],
        member_ref: String,
        mailbox_id: i64,
    ) -> StoreResult<()> {
        self.write(move |tx| {
            insert_group_tx(
                tx,
                &group_id.to_string(),
                &token_hash,
                &member_ref,
                mailbox_id,
            )
        })
        .await
    }

    async fn group_create_once(
        &self,
        device_id: DeviceId,
        key: [u8; 32],
        group: FirstMember,
        now: i64,
    ) -> StoreResult<GroupCreation> {
        self.write(move |tx| create_once_tx(tx, &device_id, &key, &group, now))
            .await
    }

    async fn group_get(&self, group_id: GroupId) -> StoreResult<Option<GroupRow>> {
        self.read(move |conn| {
            let sql = "SELECT epoch, token_hash, prev_token_hash FROM groups WHERE group_id = ?1";
            let row = conn.query_row(sql, [group_id.to_string()], |row| {
                Ok(GroupRow {
                    epoch: epoch_from(row.get(0)?)?,
                    token_hash: row.get(1)?,
                    prev_token_hash: row.get(2)?,
                })
            });
            Ok(row.optional()?)
        })
        .await
    }

    async fn group_commit(&self, input: CommitInput, now: i64) -> StoreResult<Committed> {
        let mut room = self.room();
        self.write_delivery(
            DeliveryCount::Queued,
            |(_, queued, _)| *queued,
            move |tx| {
                let mut woken = Vec::new();
                let run = |tx: &Transaction<'_>| commit_tx(tx, &input, now, &mut room, &mut woken);
                let replay = once_tx(tx, &input.scope, &input.key, now, run)?;
                // Each wake entry represents one mailbox row until deduplication:
                // the same mailbox may have received both a commit and a Welcome.
                // A replay never ran the closure and therefore queued nothing.
                let queued = u64::try_from(woken.len()).unwrap_or(u64::MAX);
                let (status, body, mailboxes) = match replay {
                    Replay::First(status, body) => {
                        woken.sort_unstable();
                        woken.dedup();
                        (status, body, woken)
                    }
                    Replay::Again(status, body) => (status, body, Vec::new()),
                };
                Ok((
                    Committed {
                        status,
                        body,
                        mailboxes,
                    },
                    queued,
                    room,
                ))
            },
        )
        .await
        .map(|(committed, _, room)| {
            room.log();
            committed
        })
    }

    async fn group_has_agent(&self, group_id: GroupId, agent_id: String) -> StoreResult<bool> {
        self.read(move |conn| {
            let sql = "SELECT EXISTS (SELECT 1 FROM group_members \
                       WHERE group_id = ?1 AND agent_id = ?2)";
            let group = group_id.to_string();
            Ok(conn.query_row(sql, [group, agent_id], |row| row.get(0))?)
        })
        .await
    }

    async fn group_has_member_from(
        &self,
        group_id: GroupId,
        member_refs: Vec<String>,
        cell_host: String,
        agent_id: String,
    ) -> StoreResult<bool> {
        self.read(move |conn| {
            let sql = "SELECT EXISTS (SELECT 1 FROM group_members \
                       WHERE group_id = ?1 AND member_ref = ?2 AND cell_host = ?3 \
                       AND device_id = ?4 AND agent_revoked_at IS NULL AND left_at IS NULL)";
            let mut statement = conn.prepare(sql)?;
            let group = group_id.to_string();
            for reference in &member_refs {
                let found = statement
                    .query_row(params![group, reference, cell_host, agent_id], |row| {
                        row.get::<_, bool>(0)
                    });
                if found? {
                    return Ok(true);
                }
            }
            Ok(false)
        })
        .await
    }

    async fn fan_out(
        &self,
        group_id: String,
        kind: ItemKind,
        bytes: Vec<u8>,
        scope: String,
        key: String,
        now: i64,
    ) -> StoreResult<Vec<i64>> {
        let mut room = self.room();
        let (reached, room) = self
            .write_delivery::<(Vec<i64>, Room), _>(
                DeliveryCount::Queued,
                |(mailboxes, _)| u64::try_from(mailboxes.len()).unwrap_or(u64::MAX),
                move |tx| {
                    let mut reached = Vec::new();
                    let run = |tx: &Transaction<'_>| {
                        reached = deliver_tx(tx, &mut room, &group_id, kind, &bytes, now)?;
                        Ok((202, Vec::new()))
                    };
                    Ok(match once_tx(tx, &scope, &key, now, run)? {
                        Replay::First(..) => (reached, room),
                        Replay::Again(..) => (Vec::new(), room),
                    })
                },
            )
            .await?;
        room.log();
        Ok(reached)
    }

    async fn groups_ended(
        &self,
        scopes: &'static [&'static str],
        at: (i64, i64),
    ) -> StoreResult<u64> {
        let since = at.0;
        let found = self.read(move |conn| ended::ended(conn, since)).await?;
        let mut deleted = 0;
        for group_id in found {
            let room = self.room();
            let gone = self.write(move |tx| ended::delete_tx(tx, &room, &group_id, at, scopes));
            deleted += u64::from(gone.await?);
        }
        Ok(deleted)
    }
}
