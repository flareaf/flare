//! Pairings (docs/guidelines/agents.md A2, A5, A6): `waiting`, `answered`,
//! `detailed`, then `approved` or `refused`, each step decided in the
//! transaction that writes it. A live pairing holds one of the cell's codes,
//! and the agent's token is kept as text here alone, until its one read.

mod steps;

use async_trait::async_trait;
use rusqlite::{Connection, OptionalExtension, Params, Row, ToSql, params};

pub(crate) use steps::{approve_tx, refuse_tx};
use steps::{from, step_tx};

use super::agents::{NewAgent, insert_agent_tx};
use super::{SqliteStore, StoreError, StoreResult};
use crate::address::PairingId;
use crate::api::delivery::agents::PairingState;
use crate::auth::tokens::random;

/// The stored state: `expired` never is. A live state past `expires_at` is
/// reported as expired.
fn parse_state(text: &str) -> Option<PairingState> {
    match text {
        "waiting" => Some(PairingState::Waiting),
        "answered" => Some(PairingState::Answered),
        "detailed" => Some(PairingState::Detailed),
        "approved" => Some(PairingState::Approved),
        "refused" => Some(PairingState::Refused),
        _ => None,
    }
}

/// Whether the pairing was decided: nothing changes it any more.
pub fn decided(state: PairingState) -> bool {
    matches!(state, PairingState::Approved | PairingState::Refused)
}

/// A pairing as stored. `expires_at` is in unix seconds.
pub struct PairingRow {
    pub pairing_id: String,
    /// `None` once the pairing has ended.
    pub code_selector: Option<String>,
    pub hello: Vec<u8>,
    pub claim_hash: [u8; 32],
    pub answer: Option<Vec<u8>>,
    pub details: Option<Vec<u8>>,
    /// The key the host proved when it left its details.
    pub agent_key: Option<[u8; 32]>,
    /// The address of the device that answered.
    pub answered_by: Option<String>,
    pub reply: Option<Vec<u8>>,
    pub state: PairingState,
    pub agent_id: Option<String>,
    /// The agent's token, from the approval until the host's first read.
    pub token_once: Option<String>,
    pub expires_at: i64,
}

/// What became of a step of a pairing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairingOutcome {
    Done,
    Unknown,
    /// Past `expires_at`, approved or refused.
    Ended,
    /// Not the stage the step follows, or not the device that answered.
    WrongState,
    /// An approval for another key than the one the host proved.
    OtherKey,
}

/// The pairing's half of an approval, as its caller checked it.
pub struct Approval {
    pub by_device: String,
    pub agent_key: [u8; 32],
    pub agent_id: String,
    pub reply: Vec<u8>,
    pub token: String,
}

#[async_trait]
pub trait PairingStore: Send + Sync {
    /// Records a pairing, `waiting` until `expires_at`, with a code no live
    /// pairing holds: `cell_number` and three random digits, after freeing
    /// the codes of ended pairings. `Conflict` when none it tried is free.
    async fn pairing_open(
        &self,
        id: PairingId,
        hello: Vec<u8>,
        claim_hash: [u8; 32],
        expires_at: i64,
        now: i64,
        cell_number: u8,
    ) -> StoreResult<String>;

    /// The waiting pairing that holds `code`, if it has not ended at `now`.
    async fn pairing_by_code(&self, code: String, now: i64) -> StoreResult<Option<PairingRow>>;

    /// The pairing, if there is one.
    async fn pairing_get(&self, id: PairingId) -> StoreResult<Option<PairingRow>>;

    /// `waiting` to `answered`, recording the answering device's address.
    async fn pairing_answer(
        &self,
        id: PairingId,
        answer: Vec<u8>,
        device_id: String,
        now: i64,
    ) -> StoreResult<PairingOutcome>;

    /// `answered` to `detailed`, recording the key the host proved.
    async fn pairing_details(
        &self,
        id: PairingId,
        details: Vec<u8>,
        agent_key: [u8; 32],
        now: i64,
    ) -> StoreResult<PairingOutcome>;

    /// Approves the pairing and makes the agent, in one transaction. An
    /// outcome other than `Done` writes nothing; `Conflict` when the
    /// agent's key is already registered, and nothing is written either.
    async fn pairing_approve(
        &self,
        id: PairingId,
        by_device: String,
        agent: NewAgent,
        reply: Vec<u8>,
        token: String,
        now: i64,
    ) -> StoreResult<PairingOutcome>;

    /// The pairing's half of an approval and nothing of an agent, for a
    /// sponsor whose cell makes the agent (A6). An outcome other than
    /// `Done` writes nothing.
    async fn pairing_approve_for(
        &self,
        id: PairingId,
        approval: Approval,
        now: i64,
    ) -> StoreResult<PairingOutcome>;

    /// Refuses the pairing, from `answered` or `detailed`.
    async fn pairing_refuse(
        &self,
        id: PairingId,
        by_device: String,
        now: i64,
    ) -> StoreResult<PairingOutcome>;

    /// The pairing, with its token taken out of the table; at or after
    /// `expires_at` without it and its code. Finding nothing, writes nothing.
    async fn pairing_take(&self, id: PairingId, now: i64) -> StoreResult<Option<PairingRow>>;

    /// Clears the codes and tokens of the pairings that have ended, deletes
    /// those that ended over an hour ago and returns how many it deleted.
    async fn pairings_expire(&self, now: i64) -> StoreResult<u64>;
}

const ROW: &str = "SELECT pairing_id, code_selector, hello, claim_hash, answer, details, \
                   agent_key, answered_by, reply, state, agent_id, token_once, expires_at \
                   FROM pairings";

/// Frees what the pairings that ended at `now` still hold, once per row.
const FREE_ENDED: &str = "UPDATE pairings SET code_selector = NULL, token_once = NULL \
                          WHERE expires_at <= ?1 \
                          AND (code_selector IS NOT NULL OR token_once IS NOT NULL)";

fn pairing_row(row: &Row<'_>) -> rusqlite::Result<PairingRow> {
    // A row this program wrote always parses; one that does not was edited.
    let state: String = row.get(9)?;
    Ok(PairingRow {
        pairing_id: row.get(0)?,
        code_selector: row.get(1)?,
        hello: row.get(2)?,
        claim_hash: row.get(3)?,
        answer: row.get(4)?,
        details: row.get(5)?,
        agent_key: row.get(6)?,
        answered_by: row.get(7)?,
        reply: row.get(8)?,
        state: parse_state(&state).ok_or(rusqlite::Error::InvalidQuery)?,
        agent_id: row.get(10)?,
        token_once: row.get(11)?,
        expires_at: row.get(12)?,
    })
}

/// The one pairing `filter` finds, if any.
fn get(conn: &Connection, filter: &str, values: impl Params) -> StoreResult<Option<PairingRow>> {
    let sql = format!("{ROW} WHERE {filter}");
    Ok(conn.query_row(&sql, values, pairing_row).optional()?)
}

#[async_trait]
impl PairingStore for SqliteStore {
    async fn pairing_open(
        &self,
        id: PairingId,
        hello: Vec<u8>,
        claim_hash: [u8; 32],
        expires_at: i64,
        now: i64,
        cell_number: u8,
    ) -> StoreResult<String> {
        self.write(move |tx| {
            // Codes free at once, which the hourly sweeper cannot do.
            tx.execute(FREE_ENDED, [now])?;
            let held = "SELECT EXISTS (SELECT 1 FROM pairings WHERE code_selector = ?1)";
            let id = id.to_string();
            // Twenty tries, then the cell's codes are as good as gone.
            for _ in 0..20 {
                let digits = u16::from_be_bytes(random::<2>()) % 1000;
                let code = format!("{cell_number}{digits:03}");
                if !tx.query_row(held, [&code], |row| row.get::<_, bool>(0))? {
                    let sql = "INSERT INTO pairings (pairing_id, code_selector, hello, \
                               claim_hash, state, expires_at) VALUES (?1, ?2, ?3, ?4, 'waiting', ?5)";
                    let values = params![id, code, hello, claim_hash, expires_at];
                    tx.execute(sql, values)?;
                    return Ok(code);
                }
            }
            Err(StoreError::Conflict)
        })
        .await
    }

    async fn pairing_by_code(&self, code: String, now: i64) -> StoreResult<Option<PairingRow>> {
        let filter = "code_selector = ?1 AND state = 'waiting' AND expires_at > ?2";
        self.read(move |conn| get(conn, filter, params![code, now]))
            .await
    }

    async fn pairing_get(&self, id: PairingId) -> StoreResult<Option<PairingRow>> {
        self.read(move |conn| get(conn, "pairing_id = ?1", [id.to_string()]))
            .await
    }

    async fn pairing_answer(
        &self,
        id: PairingId,
        answer: Vec<u8>,
        device_id: String,
        now: i64,
    ) -> StoreResult<PairingOutcome> {
        self.write(move |tx| {
            let set = "state = 'answered', answer = ?2, answered_by = ?3";
            let (id, check) = (id.to_string(), from(PairingState::Waiting));
            let values: [&dyn ToSql; 3] = [&id, &answer, &device_id];
            step_tx(tx, &id, now, check, set, &values)
        })
        .await
    }

    async fn pairing_details(
        &self,
        id: PairingId,
        details: Vec<u8>,
        agent_key: [u8; 32],
        now: i64,
    ) -> StoreResult<PairingOutcome> {
        self.write(move |tx| {
            let set = "state = 'detailed', details = ?2, agent_key = ?3";
            let (id, check) = (id.to_string(), from(PairingState::Answered));
            let values: [&dyn ToSql; 3] = [&id, &details, &agent_key];
            step_tx(tx, &id, now, check, set, &values)
        })
        .await
    }

    async fn pairing_approve(
        &self,
        id: PairingId,
        by_device: String,
        agent: NewAgent,
        reply: Vec<u8>,
        token: String,
        now: i64,
    ) -> StoreResult<PairingOutcome> {
        self.write(move |tx| {
            let approval = Approval {
                by_device,
                agent_key: agent.device.subject_key,
                agent_id: agent.device.device_id.to_string(),
                reply,
                token,
            };
            let outcome = approve_tx(tx, &id.to_string(), &approval, now)?;
            if outcome == PairingOutcome::Done {
                // An error here rolls the approval back with it.
                insert_agent_tx(tx, &agent, now)?;
            }
            Ok(outcome)
        })
        .await
    }

    async fn pairing_approve_for(
        &self,
        id: PairingId,
        approval: Approval,
        now: i64,
    ) -> StoreResult<PairingOutcome> {
        self.write(move |tx| approve_tx(tx, &id.to_string(), &approval, now))
            .await
    }

    async fn pairing_refuse(
        &self,
        id: PairingId,
        by_device: String,
        now: i64,
    ) -> StoreResult<PairingOutcome> {
        self.write(move |tx| refuse_tx(tx, &id.to_string(), &by_device, now))
            .await
    }

    async fn pairing_take(&self, id: PairingId, now: i64) -> StoreResult<Option<PairingRow>> {
        self.write(move |tx| {
            let id = id.to_string();
            let Some(mut row) = get(tx, "pairing_id = ?1", [&id])? else {
                return Ok(None);
            };
            let sql = "UPDATE pairings SET token_once = NULL, code_selector = \
                       CASE WHEN expires_at <= ?2 THEN NULL ELSE code_selector END \
                       WHERE pairing_id = ?1 \
                       AND (token_once IS NOT NULL OR code_selector IS NOT NULL)";
            tx.execute(sql, params![id, now])?;
            if row.expires_at <= now {
                row.token_once = None;
                row.code_selector = None;
            }
            Ok(Some(row))
        })
        .await
    }

    async fn pairings_expire(&self, now: i64) -> StoreResult<u64> {
        self.write(move |tx| {
            tx.execute(FREE_ENDED, [now])?;
            let sql = "DELETE FROM pairings WHERE expires_at < ?1";
            let deleted = tx.execute(sql, [now - 3600])?;
            Ok(u64::try_from(deleted).unwrap_or(u64::MAX))
        })
        .await
    }
}
