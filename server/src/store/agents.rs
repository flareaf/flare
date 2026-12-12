//! Agents (docs/guidelines/agents.md A2, A4): a `devices` row of kind
//! agent, made with its mailbox and key packages, and an `agents` row with
//! what only an agent has: its sponsor, its expiry, its revocation, its
//! rate, and the selector and SHA-256 of its token, never the token.
//! Revoking marks the agent revoked and its device removed in one
//! transaction, by its sponsor or by the operator, and purges the sponsor's
//! account when nothing of it is live any more. An account sponsors
//! `MAX_AGENTS` live agents at most, and an agent keeps `MAX_WAITING` key
//! package rows at most.

use async_trait::async_trait;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};

use super::accounts::{NewDeviceRow, insert_device_tx, remove_device_tx};
use super::keys::{KeyPackage, MAX_WAITING};
use super::outbox::{Room, notify_homes_tx};
use super::purge::{purge_if_gone_tx, tombstoned};
use super::{SqliteStore, StoreError, StoreResult};
use crate::address::{AgentId, DeviceId};
use crate::api::delivery::cells::NoticeKind;
use crate::refusal;

/// The most live agents one account sponsors: each is in every claim the
/// account's devices make for themselves.
pub const MAX_AGENTS: usize = 20;

/// Stores key packages already handed out: the reference and no bytes,
/// which is what a claimed row is. One the server holds is left as it is.
/// `Full` when the agent would then keep more than `MAX_WAITING` rows: the
/// failed transaction undoes the insert.
fn insert_claimed_tx(
    tx: &Transaction<'_>,
    device_id: &DeviceId,
    packages: &[KeyPackage],
    now: i64,
) -> StoreResult<()> {
    let device_id = device_id.to_string();
    let sql = "INSERT OR IGNORE INTO key_packages (ref, device_id, bytes, claimed_at) \
               VALUES (?1, ?2, x'', ?3)";
    let mut insert = tx.prepare(sql)?;
    for (reference, _) in packages {
        insert.execute(params![reference, device_id, now])?;
    }
    let sql = "SELECT COUNT(*) FROM key_packages WHERE device_id = ?1";
    let kept: i64 = tx.query_row(sql, [&device_id], |row| row.get(0))?;
    if kept > MAX_WAITING {
        return Err(StoreError::Full);
    }
    Ok(())
}

/// An agent as the server holds it.
#[derive(Debug)]
pub struct AgentRow {
    pub agent_id: AgentId,
    pub sponsor_identity: [u8; 32],
    pub expires_at: i64,
    pub revoked_at: Option<i64>,
    /// SHA-256 of the whole token.
    pub token_hash: [u8; 32],
    pub rate_per_minute: u32,
    /// Its device's `last_seen_at`.
    pub last_seen_at: Option<i64>,
    /// The agent's own key, its device's `subject_key`.
    pub subject_key: [u8; 32],
    /// Its sponsor's account is suspended by the operator.
    pub suspended: bool,
}

/// An agent to make. The sponsor is `device.identity_key` and the expiry
/// is `device.not_after`. It holds no token text and no reply: those are
/// the pairing's half.
pub struct NewAgent {
    pub device: NewDeviceRow,
    /// Already handed to the sponsor: stored as claimed.
    pub key_packages: Vec<KeyPackage>,
    pub token_selector: String,
    pub token_hash: [u8; 32],
    pub rate_per_minute: u32,
}

/// What a renewal brings, checked by the caller.
pub struct Renewal {
    pub credential: Vec<u8>,
    pub subject_key: [u8; 32],
    pub not_after: i64,
    pub key_packages: Vec<KeyPackage>,
}

#[async_trait]
pub trait AgentStore: Send + Sync {
    /// The agents the account sponsors, revoked and ended ones included,
    /// oldest first.
    async fn agents_of(&self, sponsor: [u8; 32]) -> StoreResult<Vec<AgentRow>>;

    /// How many agents the account sponsors that are neither revoked nor
    /// ended at `now`: what `MAX_AGENTS` bounds.
    async fn live_agents(&self, sponsor: [u8; 32], now: i64) -> StoreResult<usize>;

    async fn agent_get(&self, agent_id: AgentId) -> StoreResult<Option<AgentRow>>;

    /// The agent whose token has this selector.
    async fn agent_by_selector(&self, selector: String) -> StoreResult<Option<AgentRow>>;

    /// Moves the agent's expiry, and its device's credential and
    /// `not_after`, together, and stores the key packages as claimed.
    /// `NotFound` when the agent is not this sponsor's or is revoked;
    /// `Conflict` when `renewal.subject_key` is not the agent's key.
    async fn agent_renew(
        &self,
        sponsor: [u8; 32],
        agent_id: AgentId,
        renewal: Renewal,
        now: i64,
    ) -> StoreResult<AgentRow>;

    /// Revokes the agent and removes its device, and returns its mailbox.
    /// `None` when it was already revoked; `NotFound` when it is not this
    /// sponsor's.
    async fn agent_revoke(
        &self,
        sponsor: [u8; 32],
        agent_id: AgentId,
        now: i64,
    ) -> StoreResult<Option<i64>>;

    /// The agent's half of an approval and nothing of a pairing, for an
    /// agent whose pairing is on another cell (A6): `Conflict` when its key
    /// is registered, `Full` when the sponsor has `MAX_AGENTS` live agents.
    async fn agent_insert(&self, agent: NewAgent, now: i64) -> StoreResult<()>;

    /// Whether a device or an agent with this key is registered here.
    async fn key_registered(&self, subject_key: [u8; 32]) -> StoreResult<bool>;
}

const ROW: &str = "SELECT a.agent_id, a.sponsor_identity, a.expires_at, a.revoked_at, \
                   a.token_hash, a.rate_per_minute, d.last_seen_at, d.subject_key, \
                   s.identity_key IS NOT NULL \
                   FROM agents a JOIN devices d ON d.device_id = a.agent_id \
                   LEFT JOIN suspensions s ON s.identity_key = a.sponsor_identity";

fn agent_row(row: &Row<'_>) -> rusqlite::Result<AgentRow> {
    // A row this program wrote always parses; one that does not was edited.
    let agent_id: String = row.get(0)?;
    Ok(AgentRow {
        agent_id: agent_id
            .parse()
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        sponsor_identity: row.get(1)?,
        expires_at: row.get(2)?,
        revoked_at: row.get(3)?,
        token_hash: row.get(4)?,
        rate_per_minute: row.get(5)?,
        last_seen_at: row.get(6)?,
        subject_key: row.get(7)?,
        suspended: row.get(8)?,
    })
}

/// The agent's half of an approval, and nothing of a pairing: its device
/// and mailbox (`Conflict` when the key is registered), its key packages,
/// stored as handed out so the sponsor's welcome resolves, and its row.
/// `Full` when the sponsor already has `MAX_AGENTS` live agents.
pub(crate) fn insert_agent_tx(tx: &Transaction<'_>, agent: &NewAgent, now: i64) -> StoreResult<()> {
    if sponsored_agents_tx(tx, &agent.device.identity_key, now)?.len() >= MAX_AGENTS {
        return Err(StoreError::Full);
    }
    insert_device_tx(tx, &agent.device)?;
    insert_claimed_tx(tx, &agent.device.device_id, &agent.key_packages, now)?;
    // An agent without an end has already ended.
    let expires_at = agent.device.not_after.unwrap_or(now);
    let sql = "INSERT INTO agents (agent_id, sponsor_identity, expires_at, token_selector, \
               token_hash, rate_per_minute) VALUES (?1, ?2, ?3, ?4, ?5, ?6)";
    tx.execute(
        sql,
        params![
            agent.device.device_id.to_string(),
            agent.device.identity_key,
            expires_at,
            agent.token_selector,
            agent.token_hash,
            agent.rate_per_minute,
        ],
    )?;
    Ok(())
}

/// The ids of the account's agents that are neither revoked nor ended at
/// `now`, oldest first.
pub(crate) fn sponsored_agents_tx(
    tx: &Connection,
    sponsor: &[u8; 32],
    now: i64,
) -> rusqlite::Result<Vec<String>> {
    let sql = "SELECT agent_id FROM agents WHERE sponsor_identity = ?1 \
               AND revoked_at IS NULL AND expires_at > ?2 ORDER BY rowid";
    let mut statement = tx.prepare(sql)?;
    let rows = statement.query_map(params![sponsor, now], |row| row.get(0))?;
    rows.collect()
}

fn get_tx(tx: &Transaction<'_>, agent_id: &str) -> rusqlite::Result<Option<AgentRow>> {
    let sql = format!("{ROW} WHERE a.agent_id = ?1");
    tx.query_row(&sql, [agent_id], agent_row).optional()
}

#[async_trait]
impl AgentStore for SqliteStore {
    async fn agents_of(&self, sponsor: [u8; 32]) -> StoreResult<Vec<AgentRow>> {
        self.read(move |conn| {
            let sql = format!("{ROW} WHERE a.sponsor_identity = ?1 ORDER BY a.rowid");
            let mut statement = conn.prepare(&sql)?;
            let rows = statement.query_map([sponsor], agent_row)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
    }

    async fn live_agents(&self, sponsor: [u8; 32], now: i64) -> StoreResult<usize> {
        self.read(move |conn| Ok(sponsored_agents_tx(conn, &sponsor, now)?.len()))
            .await
    }

    async fn agent_get(&self, agent_id: AgentId) -> StoreResult<Option<AgentRow>> {
        self.read(move |conn| {
            let sql = format!("{ROW} WHERE a.agent_id = ?1");
            let row = conn.query_row(&sql, [agent_id.to_string()], agent_row);
            Ok(row.optional()?)
        })
        .await
    }

    async fn agent_by_selector(&self, selector: String) -> StoreResult<Option<AgentRow>> {
        self.read(move |conn| {
            let sql = format!("{ROW} WHERE a.token_selector = ?1");
            let row = conn.query_row(&sql, [selector], agent_row);
            Ok(row.optional()?)
        })
        .await
    }

    async fn agent_renew(
        &self,
        sponsor: [u8; 32],
        agent_id: AgentId,
        renewal: Renewal,
        now: i64,
    ) -> StoreResult<AgentRow> {
        self.write(move |tx| {
            let id = agent_id.to_string();
            let sql = "SELECT d.subject_key, a.expires_at, d.credential FROM agents a \
                       JOIN devices d ON d.device_id = a.agent_id \
                       WHERE a.agent_id = ?1 AND a.sponsor_identity = ?2 \
                       AND a.revoked_at IS NULL";
            let stored: Option<([u8; 32], i64, Vec<u8>)> = tx
                .query_row(sql, params![id, sponsor], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .optional()?;
            let (key, expires_at, credential) = stored.ok_or(StoreError::NotFound)?;
            if key != renewal.subject_key {
                return Err(StoreError::Conflict);
            }
            // Never backwards (A3): a stale device or a retried older
            // renewal cannot shorten what a newer one set. The current
            // credential sent again only adds its key packages.
            let current = renewal.not_after == expires_at && renewal.credential == credential;
            if !current && renewal.not_after <= expires_at {
                return Err(StoreError::Refused(refusal::RENEWAL_OUTDATED));
            }
            if !current {
                let sql = "UPDATE agents SET expires_at = ?2 WHERE agent_id = ?1";
                tx.execute(sql, params![id, renewal.not_after])?;
                let sql = "UPDATE devices SET credential = ?2, not_after = ?3 WHERE device_id = ?1";
                tx.execute(sql, params![id, renewal.credential, renewal.not_after])?;
            }
            let device_id: DeviceId = id.parse().map_err(|_| StoreError::NotFound)?;
            insert_claimed_tx(tx, &device_id, &renewal.key_packages, now)?;
            get_tx(tx, &id)?.ok_or(StoreError::NotFound)
        })
        .await
    }

    async fn agent_revoke(
        &self,
        sponsor: [u8; 32],
        agent_id: AgentId,
        now: i64,
    ) -> StoreResult<Option<i64>> {
        let room = self.room();
        self.write(move |tx| revoke_tx(tx, &room, &agent_id.to_string(), Some(&sponsor), now))
            .await
    }

    async fn agent_insert(&self, agent: NewAgent, now: i64) -> StoreResult<()> {
        self.write(move |tx| insert_agent_tx(tx, &agent, now)).await
    }

    async fn key_registered(&self, subject_key: [u8; 32]) -> StoreResult<bool> {
        self.read(move |conn| {
            let sql = "SELECT EXISTS (SELECT 1 FROM devices WHERE subject_key = ?1)";
            let registered = conn.query_row(sql, [subject_key], |row| row.get(0))?;
            Ok(registered || tombstoned(conn, &subject_key)?)
        })
        .await
    }
}

/// Revokes the agent and removes its device, and returns its mailbox; then
/// purges its sponsor's account if nothing of it is live any more
/// (`store::purge`). `None` when it was already revoked; `NotFound` when
/// there is no such agent, or `sponsor` is given and is not its sponsor.
/// The operator revokes with no sponsor (`store::enforcement`).
pub(crate) fn revoke_tx(
    tx: &Transaction<'_>,
    room: &Room,
    agent_id: &str,
    sponsor: Option<&[u8; 32]>,
    now: i64,
) -> StoreResult<Option<i64>> {
    let sql = "SELECT a.revoked_at, m.mailbox_id, a.sponsor_identity FROM agents a \
               JOIN mailboxes m ON m.device_id = a.agent_id WHERE a.agent_id = ?1";
    let found: Option<(Option<i64>, i64, [u8; 32])> = tx
        .query_row(sql, [agent_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .optional()?;
    let (revoked_at, mailbox_id, of) = found.ok_or(StoreError::NotFound)?;
    if sponsor.is_some_and(|sponsor| *sponsor != of) {
        return Err(StoreError::NotFound);
    }
    if revoked_at.is_some() {
        return Ok(None);
    }
    let sql = "UPDATE agents SET revoked_at = ?2 WHERE agent_id = ?1";
    tx.execute(sql, params![agent_id, now])?;
    let device_id: DeviceId = agent_id.parse().map_err(|_| StoreError::NotFound)?;
    // Before the removal forgets the groups it was handed into: each home
    // stops the group's commits until one removes it (A4).
    notify_homes_tx(tx, room, agent_id, NoticeKind::AgentRevoked, now)?;
    remove_device_tx(tx, room, &device_id, now)?;
    purge_if_gone_tx(tx, room, &of, now)?;
    Ok(Some(mailbox_id))
}
