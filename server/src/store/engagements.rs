//! Engagement invites (docs/guidelines/keys.md K3, K4, K13;
//! docs/guidelines/envelopes.md E9; docs/guidelines/agents.md A8, A10):
//! the only reader and writer of `engagements`. An invite is one open seat
//! in one room: the secret's hash, the room, an optional recipient, an end
//! and the sealed bundle at the highest epoch a member stored. Declining it,
//! withdrawing it, taking it and its end close it in one transaction, and a
//! decline or an end queues the room's `seat` notice in the same one. A
//! closed invite keeps its row without its bundle until `KEEP_ENDED_SECS`
//! after its end, so its secret is answered as gone.

use async_trait::async_trait;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};

use super::mailbox::{SeatState, seat_tx};
use super::{SqliteStore, StoreError, StoreResult, require_live_device};
use crate::address::random_local;
use crate::delivery_metrics::DeliveryCount;
use crate::refusal;

mod join;

pub use join::{JoinInput, Joined, SeatProof};
use join::{join_tx, joined_elsewhere_tx};

/// How long a closed invite's row stays: what a mailbox item may wait.
pub const KEEP_ENDED_SECS: i64 = 30 * 86_400;
/// The random digits after a selector's cell number: 75 bits.
const SELECTOR_DIGITS: usize = 15;

/// What a member gives to open a seat.
pub struct NewEngagement {
    pub group_id: String,
    pub secret_hash: [u8; 32],
    pub recipient: Option<[u8; 32]>,
    pub expires_at: i64,
}

/// An invite as its bearer's proof needs it: never its bundle.
pub struct EngagementRow {
    pub selector: String,
    pub secret_hash: [u8; 32],
    pub group_id: String,
    /// Whether the seat can still be taken at `now`: not closed, not past
    /// its end.
    pub open: bool,
}

/// The sealed bundle as a member last stored it.
pub struct Bundle {
    pub bytes: Vec<u8>,
    pub epoch: u64,
    pub expires_at: i64,
}

/// A member of the room, by the device that signed.
pub struct Signer {
    pub device_id: String,
    pub mailbox_id: i64,
}

#[async_trait]
pub trait EngagementStore: Send + Sync {
    /// Opens a seat in `new.group_id` and returns the selector it minted:
    /// `cell_number` and 15 random base32 digits. Refused `not_a_member`
    /// when the signer's mailbox is not in the room.
    async fn engagement_register(
        &self,
        new: NewEngagement,
        signer: Signer,
        cell_number: u8,
        now: i64,
    ) -> StoreResult<String>;

    /// The invite under `selector`, open or closed, at `now`.
    async fn engagement_get(
        &self,
        selector: String,
        now: i64,
    ) -> StoreResult<Option<EngagementRow>>;

    /// The bundle of an open invite that has one. `None` otherwise.
    async fn engagement_bundle(&self, selector: String, now: i64) -> StoreResult<Option<Bundle>>;

    /// Stores `bundle` sealed at `epoch`, unless the invite holds one of a
    /// later epoch. Refused `not_a_member`, `engagement_gone` (closed, ended
    /// or unknown) or `stale_epoch`.
    async fn engagement_replace_bundle(
        &self,
        selector: String,
        signer: Signer,
        epoch: u64,
        bundle: Vec<u8>,
        now: i64,
    ) -> StoreResult<()>;

    /// Closes an open invite of a room the signer is in. Unknown and closed
    /// invites change nothing. Refused `not_a_member`.
    async fn engagement_withdraw(
        &self,
        selector: String,
        signer: Signer,
        now: i64,
    ) -> StoreResult<()>;

    /// Closes the open invite whose secret hashes to `secret_hash` and
    /// queues `seat {declined}` to its room. Returns the local mailboxes to
    /// wake. Refused `engagement_gone` when it is not open.
    async fn engagement_decline(
        &self,
        selector: String,
        secret_hash: [u8; 32],
        now: i64,
    ) -> StoreResult<Vec<i64>>;

    /// Takes the seat: in one transaction the invite is checked open with
    /// this secret and for this account, the external commit is applied at
    /// the room's epoch and the invite closes. Refused `engagement_gone`,
    /// `not_recipient` or `member_ref`; `Conflict` when the room's epoch is
    /// not `join.epoch`, which leaves the invite open.
    async fn engagement_join(
        &self,
        seat: SeatProof,
        join: JoinInput,
        now: i64,
    ) -> StoreResult<Joined>;

    /// On the joiner's cell: the mailbox the home's hand-offs for
    /// `member_ref` in `group_id` reach, after a forwarded join.
    async fn engagement_joined_elsewhere(
        &self,
        group_id: String,
        member_ref: String,
        mailbox_id: i64,
    ) -> StoreResult<()>;

    /// Closes every open invite past its end, each with `seat {expired}` to
    /// its room, and deletes the rows closed `KEEP_ENDED_SECS` ago. Returns
    /// how many rows that was and the local mailboxes to wake.
    async fn engagements_expire(&self, now: i64) -> StoreResult<(u64, Vec<i64>)>;
}

/// Whether the signer is a live device whose mailbox is in the room.
pub(crate) fn require_member_tx(
    tx: &Transaction<'_>,
    group_id: &str,
    signer: &Signer,
    now: i64,
) -> StoreResult<()> {
    require_live_device(tx, &signer.device_id, now)?;
    let sql = "SELECT EXISTS (SELECT 1 FROM group_members WHERE group_id = ?1 AND mailbox_id = ?2)";
    let member: bool = tx.query_row(sql, params![group_id, signer.mailbox_id], |row| row.get(0))?;
    if member {
        Ok(())
    } else {
        Err(StoreError::Refused(refusal::NOT_A_MEMBER))
    }
}

/// The room of an invite that is still open at `now`.
pub(crate) fn open_group_tx(
    conn: &Connection,
    selector: &str,
    now: i64,
) -> StoreResult<Option<String>> {
    let sql = "SELECT group_id FROM engagements \
               WHERE selector = ?1 AND ended_at IS NULL AND expires_at > ?2";
    Ok(conn
        .query_row(sql, params![selector, now], |row| row.get(0))
        .optional()?)
}

/// Closes an invite: no bundle, and the time it ended.
pub(crate) fn close_tx(tx: &Transaction<'_>, selector: &str, now: i64) -> StoreResult<()> {
    let sql = "UPDATE engagements SET ended_at = ?2, bundle = NULL, bundle_epoch = NULL \
               WHERE selector = ?1";
    tx.execute(sql, params![selector, now])?;
    Ok(())
}

fn engagement_row(row: &Row<'_>) -> rusqlite::Result<EngagementRow> {
    Ok(EngagementRow {
        selector: row.get(0)?,
        secret_hash: row.get(1)?,
        group_id: row.get(2)?,
        open: row.get(3)?,
    })
}

fn epoch_sql(epoch: u64) -> StoreResult<i64> {
    i64::try_from(epoch).map_err(|_| StoreError::Refused(refusal::EPOCH))
}

#[async_trait]
impl EngagementStore for SqliteStore {
    async fn engagement_register(
        &self,
        new: NewEngagement,
        signer: Signer,
        cell_number: u8,
        now: i64,
    ) -> StoreResult<String> {
        self.write(move |tx| {
            require_member_tx(tx, &new.group_id, &signer, now)?;
            let taken = "SELECT EXISTS (SELECT 1 FROM engagements WHERE selector = ?1)";
            // 75 random bits: a second try is already unlikely.
            for _ in 0..3 {
                let digits: String = random_local().chars().take(SELECTOR_DIGITS).collect();
                let selector = format!("{cell_number}{digits}");
                if tx.query_row(taken, [&selector], |row| row.get::<_, bool>(0))? {
                    continue;
                }
                let sql = "INSERT INTO engagements \
                           (selector, secret_hash, group_id, recipient, expires_at) \
                           VALUES (?1, ?2, ?3, ?4, ?5)";
                let values = params![
                    selector,
                    new.secret_hash,
                    new.group_id,
                    new.recipient,
                    new.expires_at
                ];
                tx.execute(sql, values)?;
                return Ok(selector);
            }
            Err(StoreError::Conflict)
        })
        .await
    }

    async fn engagement_get(
        &self,
        selector: String,
        now: i64,
    ) -> StoreResult<Option<EngagementRow>> {
        self.read(move |conn| {
            let sql = "SELECT selector, secret_hash, group_id, \
                       ended_at IS NULL AND expires_at > ?2 FROM engagements WHERE selector = ?1";
            let row = conn.query_row(sql, params![selector, now], engagement_row);
            Ok(row.optional()?)
        })
        .await
    }

    async fn engagement_bundle(&self, selector: String, now: i64) -> StoreResult<Option<Bundle>> {
        self.read(move |conn| {
            let sql = "SELECT bundle, bundle_epoch, expires_at FROM engagements \
                       WHERE selector = ?1 AND ended_at IS NULL AND expires_at > ?2 \
                       AND bundle IS NOT NULL";
            let row = conn.query_row(sql, params![selector, now], |row| {
                let epoch: i64 = row.get(1)?;
                Ok(Bundle {
                    bytes: row.get(0)?,
                    epoch: u64::try_from(epoch).map_err(|_| rusqlite::Error::InvalidQuery)?,
                    expires_at: row.get(2)?,
                })
            });
            Ok(row.optional()?)
        })
        .await
    }

    async fn engagement_replace_bundle(
        &self,
        selector: String,
        signer: Signer,
        epoch: u64,
        bundle: Vec<u8>,
        now: i64,
    ) -> StoreResult<()> {
        let epoch = epoch_sql(epoch)?;
        self.write(move |tx| {
            let group_id = open_group_tx(tx, &selector, now)?;
            let group_id = group_id.ok_or(StoreError::Refused(refusal::ENGAGEMENT_GONE))?;
            require_member_tx(tx, &group_id, &signer, now)?;
            // The highest epoch stays: two members that re-seal after one
            // commit store the same epoch, and a slower one an older.
            let sql = "UPDATE engagements SET bundle = ?2, bundle_epoch = ?3 \
                       WHERE selector = ?1 AND (bundle_epoch IS NULL OR bundle_epoch <= ?3)";
            match tx.execute(sql, params![selector, bundle, epoch])? {
                0 => Err(StoreError::Refused(refusal::STALE_EPOCH)),
                _ => Ok(()),
            }
        })
        .await
    }

    async fn engagement_withdraw(
        &self,
        selector: String,
        signer: Signer,
        now: i64,
    ) -> StoreResult<()> {
        self.write(move |tx| {
            let Some(group_id) = open_group_tx(tx, &selector, now)? else {
                return Ok(());
            };
            require_member_tx(tx, &group_id, &signer, now)?;
            close_tx(tx, &selector, now)
        })
        .await
    }

    async fn engagement_decline(
        &self,
        selector: String,
        secret_hash: [u8; 32],
        now: i64,
    ) -> StoreResult<Vec<i64>> {
        let mut room = self.room();
        let (woken, room) = self
            .write_delivery::<(Vec<i64>, _), _>(
                DeliveryCount::Queued,
                |(woken, _)| u64::try_from(woken.len()).unwrap_or(u64::MAX),
                move |tx| {
                    // Read again here: what the proof read may have closed
                    // since, and the hash names the secret that was proved.
                    let sql = "UPDATE engagements SET ended_at = ?3, bundle = NULL, \
                               bundle_epoch = NULL WHERE selector = ?1 AND secret_hash = ?2 \
                               AND ended_at IS NULL AND expires_at > ?3 RETURNING group_id";
                    let found = tx
                        .query_row(sql, params![selector, secret_hash, now], |row| {
                            row.get::<_, String>(0)
                        })
                        .optional()?;
                    let group_id = found.ok_or(StoreError::Refused(refusal::ENGAGEMENT_GONE))?;
                    let state = SeatState::Declined;
                    let woken = seat_tx(tx, &mut room, &group_id, &selector, state, now)?;
                    Ok((woken, room))
                },
            )
            .await?;
        room.log();
        Ok(woken)
    }

    async fn engagement_join(
        &self,
        seat: SeatProof,
        join: JoinInput,
        now: i64,
    ) -> StoreResult<Joined> {
        let mut room = self.room();
        let (joined, room) = self
            .write_delivery::<(Joined, _), _>(
                DeliveryCount::Queued,
                |(joined, _)| u64::try_from(joined.woken.len()).unwrap_or(u64::MAX),
                move |tx| {
                    let joined = join_tx(tx, &mut room, &seat, &join, now)?;
                    Ok((joined, room))
                },
            )
            .await?;
        room.log();
        Ok(joined)
    }

    async fn engagement_joined_elsewhere(
        &self,
        group_id: String,
        member_ref: String,
        mailbox_id: i64,
    ) -> StoreResult<()> {
        self.write(move |tx| joined_elsewhere_tx(tx, &group_id, &member_ref, mailbox_id))
            .await
    }

    async fn engagements_expire(&self, now: i64) -> StoreResult<(u64, Vec<i64>)> {
        let mut room = self.room();
        let (done, room) = self
            .write_delivery::<((u64, Vec<i64>), _), _>(
                DeliveryCount::Queued,
                |((_, woken), _)| u64::try_from(woken.len()).unwrap_or(u64::MAX),
                move |tx| {
                    let sql = "UPDATE engagements SET ended_at = ?1, bundle = NULL, \
                               bundle_epoch = NULL WHERE ended_at IS NULL AND expires_at <= ?1 \
                               RETURNING selector, group_id";
                    let ended: Vec<(String, String)> = {
                        let mut statement = tx.prepare(sql)?;
                        let rows =
                            statement.query_map([now], |row| Ok((row.get(0)?, row.get(1)?)))?;
                        rows.collect::<rusqlite::Result<_>>()?
                    };
                    let mut woken = Vec::new();
                    for (selector, group_id) in &ended {
                        let state = SeatState::Expired;
                        woken.extend(seat_tx(tx, &mut room, group_id, selector, state, now)?);
                    }
                    let sql = "DELETE FROM engagements WHERE ended_at <= ?1";
                    let deleted = tx.execute(sql, [now - KEEP_ENDED_SECS])?;
                    let count = ended.len().saturating_add(deleted);
                    Ok(((u64::try_from(count).unwrap_or(u64::MAX), woken), room))
                },
            )
            .await?;
        room.log();
        Ok(done)
    }
}
