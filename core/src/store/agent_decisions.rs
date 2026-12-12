//! The approving device journals its exact signed and sealed decision before
//! submitting it (docs/guidelines/envelopes.md E2; docs/guidelines/agents.md A3–A5).

use rusqlite::{Connection, OptionalExtension, Row, params};

use super::StoreError;

pub(crate) const MIGRATION: &str = "CREATE TABLE agent_decisions (
    pairing_id TEXT PRIMARY KEY NOT NULL,
    device_id TEXT NOT NULL,
    agent_key BLOB NOT NULL CHECK (length(agent_key) = 32),
    envelope BLOB NOT NULL,
    card BLOB NOT NULL,
    sealed_reply BLOB NOT NULL,
    expires_at INTEGER NOT NULL,
    approved_on TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    not_before INTEGER NOT NULL
) STRICT;
CREATE INDEX agent_decisions_due
    ON agent_decisions (device_id, not_before, created_at, pairing_id);";

#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub(crate) struct PendingDecision {
    pub pairing_id: String,
    pub device_id: String,
    pub agent_key: [u8; 32],
    pub envelope: Vec<u8>,
    pub card: Vec<u8>,
    pub sealed_reply: Vec<u8>,
    pub expires_at: i64,
    pub approved_on: String,
    pub created_at: i64,
    pub not_before: i64,
}

const SELECT: &str = "SELECT pairing_id, device_id, agent_key, envelope, card, sealed_reply,
    expires_at, approved_on, created_at, not_before FROM agent_decisions";

fn decision(row: &Row<'_>) -> rusqlite::Result<PendingDecision> {
    Ok(PendingDecision {
        pairing_id: row.get(0)?,
        device_id: row.get(1)?,
        agent_key: row.get(2)?,
        envelope: row.get(3)?,
        card: row.get(4)?,
        sealed_reply: row.get(5)?,
        expires_at: row.get(6)?,
        approved_on: row.get(7)?,
        created_at: row.get(8)?,
        not_before: row.get(9)?,
    })
}

/// False means the first approval still owns this pairing id unchanged.
pub(crate) fn begin(conn: &Connection, pending: &PendingDecision) -> Result<bool, StoreError> {
    Ok(conn.execute(
        "INSERT INTO agent_decisions (pairing_id, device_id, agent_key, envelope, card,
            sealed_reply, expires_at, approved_on, created_at, not_before)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT (pairing_id) DO NOTHING",
        params![
            pending.pairing_id,
            pending.device_id,
            pending.agent_key,
            pending.envelope,
            pending.card,
            pending.sealed_reply,
            pending.expires_at,
            pending.approved_on,
            pending.created_at,
            pending.not_before,
        ],
    )? == 1)
}

pub(crate) fn get(conn: &Connection, id: &str) -> Result<Option<PendingDecision>, StoreError> {
    Ok(conn
        .prepare_cached(&format!("{SELECT} WHERE pairing_id = ?1"))?
        .query_row([id], decision)
        .optional()?)
}

pub(crate) fn due(
    conn: &Connection,
    device_id: &str,
    now: i64,
) -> Result<Option<PendingDecision>, StoreError> {
    Ok(conn
        .prepare_cached(&format!(
            "{SELECT} WHERE device_id = ?1 AND not_before <= ?2
             ORDER BY not_before, created_at, pairing_id LIMIT 1"
        ))?
        .query_row(params![device_id, now], decision)
        .optional()?)
}

pub(crate) fn postpone(
    conn: &Connection,
    id: &str,
    device_id: &str,
    until: i64,
) -> Result<bool, StoreError> {
    Ok(conn.execute(
        "UPDATE agent_decisions SET not_before = ?3 WHERE pairing_id = ?1 AND device_id = ?2",
        params![id, device_id, until],
    )? == 1)
}

pub(crate) fn clear(conn: &Connection, id: &str, device_id: &str) -> Result<bool, StoreError> {
    Ok(conn.execute(
        "DELETE FROM agent_decisions WHERE pairing_id = ?1 AND device_id = ?2",
        params![id, device_id],
    )? == 1)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn journal() -> rusqlite::Result<Connection> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(MIGRATION)?;
        Ok(conn)
    }

    fn pending(id: &str, not_before: i64) -> PendingDecision {
        PendingDecision {
            pairing_id: id.into(),
            device_id: "approver".into(),
            agent_key: [7; 32],
            envelope: vec![0, 1],
            card: vec![2, 0],
            sealed_reply: vec![3, 0, 255],
            expires_at: 100,
            approved_on: "Approving phone".into(),
            created_at: 5,
            not_before,
        }
    }

    #[test]
    fn repeated_approval_preserves_first_evidence() {
        let conn = journal().unwrap();
        let first = pending("pairing", 10);
        assert!(begin(&conn, &first).unwrap());
        let replacement = PendingDecision {
            device_id: "other".into(),
            agent_key: [8; 32],
            envelope: vec![4],
            card: vec![5],
            sealed_reply: vec![6],
            expires_at: 200,
            approved_on: "Other phone".into(),
            created_at: 11,
            ..pending("pairing", 15)
        };
        assert!(!begin(&conn, &replacement).unwrap());
        assert_eq!(get(&conn, "pairing").unwrap(), Some(first));
    }

    #[test]
    fn only_the_approving_device_can_retry_or_clear() {
        let conn = journal().unwrap();
        let first = pending("pairing", 10);
        assert!(begin(&conn, &first).unwrap());
        assert_eq!(due(&conn, "other", 10).unwrap(), None);
        assert!(!postpone(&conn, "pairing", "other", 20).unwrap());
        assert!(!clear(&conn, "pairing", "other").unwrap());
        assert_eq!(due(&conn, "approver", 10).unwrap(), Some(first));
        assert!(clear(&conn, "pairing", "approver").unwrap());
        assert_eq!(get(&conn, "pairing").unwrap(), None);
    }

    #[test]
    fn retry_dates_stagger_work_and_clear_rolls_back() {
        let mut conn = journal().unwrap();
        let mut first = pending("first", 10);
        let second = pending("second", 15);
        assert!(begin(&conn, &second).unwrap());
        assert!(begin(&conn, &first).unwrap());
        assert_eq!(due(&conn, "approver", 9).unwrap(), None);
        assert_eq!(due(&conn, "approver", 10).unwrap().as_ref(), Some(&first));
        assert!(postpone(&conn, "first", "approver", 20).unwrap());
        first.not_before = 20;
        assert_eq!(due(&conn, "approver", 14).unwrap(), None);
        assert_eq!(due(&conn, "approver", 20).unwrap().as_ref(), Some(&second));

        let tx = conn.transaction().unwrap();
        assert!(clear(&tx, "second", "approver").unwrap());
        assert_eq!(due(&tx, "approver", 20).unwrap(), Some(first));
        tx.rollback().unwrap();
        assert_eq!(due(&conn, "approver", 20).unwrap(), Some(second));
    }

    #[test]
    fn malformed_key_is_a_store_failure_not_an_absent_decision() {
        let conn = journal().unwrap();
        assert!(begin(&conn, &pending("pairing", 10)).unwrap());
        conn.execute_batch(
            "PRAGMA ignore_check_constraints = ON;
             UPDATE agent_decisions SET agent_key = X'00' WHERE pairing_id = 'pairing';",
        )
        .unwrap();
        assert!(matches!(get(&conn, "pairing"), Err(StoreError::Db)));
        assert!(matches!(due(&conn, "approver", 10), Err(StoreError::Db)));
    }
}
