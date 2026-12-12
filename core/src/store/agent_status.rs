//! The accepted working signal for one authenticated agent in one room
//! (ARCHITECTURE.md §6; docs/guidelines/envelopes.md E2, E4).

use rusqlite::{Connection, OptionalExtension, params};

use super::{StoreError, sql_uint};
use crate::outcome::ConnectedApp;

pub(super) const MIGRATION: &str = "CREATE TABLE agent_status (
    chat_id TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    agent_key BLOB NOT NULL CHECK (length(agent_key) = 32),
    sent_at INTEGER NOT NULL CHECK (sent_at > 0),
    event_id TEXT NOT NULL,
    working_until INTEGER,
    PRIMARY KEY (chat_id, agent_key)
) WITHOUT ROWID;
CREATE INDEX agent_status_next ON agent_status (working_until) WHERE working_until IS NOT NULL;
CREATE TABLE agent_apps (
    agent_key BLOB PRIMARY KEY REFERENCES agents(agent_key) ON DELETE CASCADE,
    client TEXT NOT NULL,
    last_used INTEGER NOT NULL CHECK (last_used >= 0)
) WITHOUT ROWID;";

pub(super) const APP_VERSIONS_MIGRATION: &str = "CREATE TABLE agent_app_versions (
    agent_key BLOB PRIMARY KEY REFERENCES agents(agent_key) ON DELETE CASCADE,
    sent_at INTEGER NOT NULL CHECK (sent_at > 0),
    event_id TEXT NOT NULL
) STRICT;";

pub(crate) fn set(
    conn: &Connection,
    chat: &str,
    key: &[u8; 32],
    at: u64,
    id: &str,
    until: Option<u64>,
) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "INSERT INTO agent_status (chat_id, agent_key, sent_at, event_id, working_until)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (chat_id, agent_key) DO UPDATE SET sent_at = excluded.sent_at,
            event_id = excluded.event_id, working_until = excluded.working_until
         WHERE (excluded.sent_at, excluded.event_id) > (sent_at, event_id)",
        )?
        .execute(params![
            chat,
            key.as_slice(),
            sql_uint(at)?,
            id,
            until.map(sql_uint).transpose()?
        ])?
        == 1)
}

pub(crate) fn working(
    conn: &Connection,
    chat: &str,
    key: &[u8; 32],
    now: u64,
) -> Result<bool, StoreError> {
    Ok(conn.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM agent_status WHERE chat_id = ?1 AND agent_key = ?2 AND working_until > ?3)",
    )?.query_row(params![chat,key.as_slice(),sql_uint(now)?], |row| row.get(0))?)
}

/// Return the chats whose display just expired and the next wake. Keep the
/// last event version so an authenticated old replay cannot restart it.
pub(crate) fn expire(
    conn: &Connection,
    now: u64,
) -> Result<(Vec<String>, Option<u64>), StoreError> {
    let chat_ids = conn.prepare_cached(
        "UPDATE agent_status SET working_until = NULL WHERE working_until <= ?1 RETURNING chat_id",
    )?.query_map([sql_uint(now)?], |row| row.get(0))?.collect::<Result<Vec<_>, _>>()?;
    let next: Option<i64> = conn
        .prepare_cached(
            "SELECT min(working_until) FROM agent_status WHERE working_until IS NOT NULL",
        )?
        .query_row([], |row| row.get(0))?;
    Ok((chat_ids, next.map(|at| at as u64)))
}

/// Preserve the latest version even when sign-out clears the display row.
pub(crate) fn set_app(
    conn: &Connection,
    key: &[u8; 32],
    at: u64,
    id: &str,
    app: Option<&ConnectedApp>,
) -> Result<bool, StoreError> {
    if conn.prepare_cached(
        "INSERT INTO agent_app_versions (agent_key, sent_at, event_id) VALUES (?1, ?2, ?3)
         ON CONFLICT (agent_key) DO UPDATE SET sent_at = excluded.sent_at, event_id = excluded.event_id
         WHERE (excluded.sent_at, excluded.event_id) > (sent_at, event_id)"
    )?.execute(params![key.as_slice(), sql_uint(at)?, id])? == 0 {
        return Ok(false);
    }
    if let Some(app) = app {
        conn.prepare_cached(
            "INSERT INTO agent_apps (agent_key, client, last_used) VALUES (?1, ?2, ?3)
             ON CONFLICT (agent_key) DO UPDATE SET client = excluded.client, last_used = excluded.last_used"
        )?.execute(params![key.as_slice(), app.client, sql_uint(app.last_used)?])?;
        return Ok(true);
    }
    Ok(conn
        .prepare_cached("DELETE FROM agent_apps WHERE agent_key = ?1")?
        .execute([key.as_slice()])?
        != 0)
}

pub(crate) fn app(conn: &Connection, key: &[u8; 32]) -> Result<Option<ConnectedApp>, StoreError> {
    conn.prepare_cached("SELECT client, last_used FROM agent_apps WHERE agent_key = ?1")?
        .query_row([key.as_slice()], |row| {
            Ok(ConnectedApp {
                client: row.get(0)?,
                last_used: row.get::<_, i64>(1)? as u64,
            })
        })
        .optional()
        .map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expiry_removes_the_working_signal_without_reaccepting_an_old_report()
    -> Result<(), StoreError> {
        let mut conn = Connection::open_in_memory()?;
        super::super::schema::migrate(&mut conn)?;
        super::super::chats::insert(
            &conn,
            &crate::store::chats::NewChat {
                id: "room",
                mls_group_id: b"room",
                group_id: Some("delivery"),
                peer_identity: None,
                name_from_invite: None,
                kind: crate::outcome::ChatKind::Group,
            },
            1,
        )?;
        let agent = [7; 32];
        assert!(set(&conn, "room", &agent, 20, "now", Some(60_020))?);
        assert_eq!(expire(&conn, 60_019)?, (vec![], Some(60_020)));
        assert!(working(&conn, "room", &agent, 60_019)?);
        assert_eq!(expire(&conn, 60_020)?, (vec!["room".to_owned()], None));
        assert!(!set(&conn, "room", &agent, 20, "now", Some(120_000))?);
        assert!(!set(
            &conn,
            "room",
            &agent,
            19,
            "late old packet",
            Some(120_000)
        )?);
        assert!(!working(&conn, "room", &agent, 60_021)?);
        assert!(set(&conn, "room", &agent, 60_021, "fresh", Some(120_021))?);
        assert!(working(&conn, "room", &agent, 60_021)?);
        Ok(())
    }

    #[test]
    fn an_old_app_report_cannot_undo_an_authenticated_sign_out() -> Result<(), StoreError> {
        let mut conn = Connection::open_in_memory()?;
        conn.execute_batch("PRAGMA foreign_keys = ON")?;
        super::super::schema::migrate(&mut conn)?;
        let agent = [7u8; 32];
        conn.execute(
            "INSERT INTO agents (id, agent_key, label, credential_expires_at, state,
            needs_renewal, expires_at, approved_on, created_at) VALUES
            ('id', ?1, 'agent', 500, 'active', 0, 500, 'phone', 1)",
            [agent.as_slice()],
        )?;
        let signed = ConnectedApp {
            client: "app.example".into(),
            last_used: 1,
        };
        assert!(set_app(&conn, &agent, 1_000, "first", Some(&signed))?);
        assert!(app(&conn, &agent)?.is_some());
        assert!(set_app(&conn, &agent, 2_000, "signed-out", None)?);
        assert!(!set_app(&conn, &agent, 1_100, "delayed", Some(&signed))?);
        assert!(app(&conn, &agent)?.is_none());
        assert!(set_app(&conn, &agent, 2_100, "new-sign-in", Some(&signed))?);
        assert!(app(&conn, &agent)?.is_some());
        Ok(())
    }
}
