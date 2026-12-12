//! Host-only sponsor settings and status rate limits (ARCHITECTURE.md §6;
//! docs/guidelines/envelopes.md E2, docs/guidelines/agents.md A1).

use rusqlite::{Connection, OptionalExtension, params};

use super::{StoreError, sql_uint};
use crate::agents::outcome::AgentChatSetting;

pub(super) const MIGRATION: &str = r#"
CREATE TABLE host_settings (
    group_key BLOB NOT NULL PRIMARY KEY,
    send_without_asking INTEGER NOT NULL CHECK (send_without_asking IN (0, 1)),
    until INTEGER CHECK (until >= 0),
    mentions_only INTEGER NOT NULL CHECK (mentions_only IN (0, 1)),
    at INTEGER NOT NULL CHECK (at >= 0),
    event_id TEXT NOT NULL
) STRICT;
CREATE TABLE host_status_sent (
    chat_id TEXT NOT NULL PRIMARY KEY,
    at INTEGER NOT NULL CHECK (at >= 0)
) STRICT;
"#;

pub(crate) fn get(conn: &Connection, group: &[u8]) -> Result<AgentChatSetting, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT send_without_asking, until, mentions_only FROM host_settings WHERE group_key = ?1",
        )?
        .query_row([group], |row| {
            Ok(AgentChatSetting {
                send_without_asking: row.get(0)?,
                without_asking_until: row.get::<_, Option<i64>>(1)?.map(|until| until as u64),
                mentions_only: row.get(2)?,
            })
        })
        .optional()?
        .unwrap_or(AgentChatSetting {
            send_without_asking: false,
            without_asking_until: None,
            mentions_only: false,
        }))
}

/// The MLS id is stable even when this host has not yet joined the room.
pub(crate) fn put(
    conn: &Connection,
    group: &[u8],
    setting: &AgentChatSetting,
    at: u64,
    id: &str,
) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "INSERT INTO host_settings (group_key, send_without_asking, until, mentions_only, at, event_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (group_key) DO UPDATE SET
                 send_without_asking = excluded.send_without_asking, until = excluded.until,
                 mentions_only = excluded.mentions_only, at = excluded.at, event_id = excluded.event_id
             WHERE (excluded.at, excluded.event_id) > (host_settings.at, host_settings.event_id)",
        )?
        .execute(params![
            group,
            setting.send_without_asking,
            setting.without_asking_until.map(sql_uint).transpose()?,
            setting.mentions_only,
            sql_uint(at)?,
            id,
        ])? == 1)
}

pub(crate) fn allows_direct(setting: &AgentChatSetting, now: u64) -> bool {
    setting.send_without_asking && setting.without_asking_until.is_none_or(|until| now < until)
}

/// Claim within the caller's send transaction; both clocks use Unix seconds.
pub(crate) fn claim_status(conn: &Connection, chat: &str, now: u64) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "INSERT INTO host_status_sent (chat_id, at) VALUES (?1, ?2)
             ON CONFLICT (chat_id) DO UPDATE SET at = excluded.at
             WHERE excluded.at - host_status_sent.at >= 10",
        )?
        .execute(params![chat, sql_uint(now)?])?
        == 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lapsed_setting_holds_again_and_is_not_forgotten() -> Result<(), StoreError> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(MIGRATION)?;
        let deadline = AgentChatSetting {
            send_without_asking: true,
            without_asking_until: Some(100),
            mentions_only: true,
        };
        assert!(put(&conn, b"future room", &deadline, 25, "a")?);
        let loaded = get(&conn, b"future room")?;
        assert!(allows_direct(&loaded, 99));
        assert!(!allows_direct(&loaded, 100));
        assert!(loaded.mentions_only);
        assert!(!allows_direct(&get(&conn, b"different room")?, 99));
        Ok(())
    }

    #[test]
    fn newest_setting_wins_by_time_then_event_id() -> Result<(), StoreError> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(MIGRATION)?;
        let restricted = get(&conn, b"room")?;
        let free = AgentChatSetting {
            send_without_asking: true,
            ..restricted
        };
        assert!(put(&conn, b"room", &free, 20, "b")?);
        assert!(!put(&conn, b"room", &restricted, 19, "z")?);
        assert!(!put(&conn, b"room", &restricted, 20, "a")?);
        assert!(!put(&conn, b"room", &restricted, 20, "b")?);
        assert_eq!(get(&conn, b"room")?, free);
        assert!(put(&conn, b"room", &restricted, 20, "c")?);
        assert_eq!(get(&conn, b"room")?, restricted);
        Ok(())
    }

    #[test]
    fn status_claim_survives_reopen_without_sliding_on_rejection() -> Result<(), StoreError> {
        let dir = tempfile::tempdir().map_err(|_| StoreError::Db)?;
        let path = dir.path().join("host.db");
        let conn = Connection::open(&path)?;
        conn.execute_batch(MIGRATION)?;
        assert!(claim_status(&conn, "a", 100)?);
        drop(conn);
        let conn = Connection::open(&path)?;
        assert!(!claim_status(&conn, "a", 99)?);
        assert!(!claim_status(&conn, "a", 109)?);
        assert!(claim_status(&conn, "b", 109)?);
        assert!(claim_status(&conn, "a", 110)?);
        assert!(!claim_status(&conn, "a", 110)?);
        Ok(())
    }
}
