//! Disappearing timers and indexed local deadlines (ARCHITECTURE.md D10, §8;
//! docs/guidelines/envelopes.md E2).

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, params};

use super::{StoreError, read_optional_uint, read_uint, sql_uint};

pub(super) const MIGRATION: &str = "
    ALTER TABLE chats ADD COLUMN timer INTEGER;
    ALTER TABLE chats ADD COLUMN timer_at INTEGER;
    ALTER TABLE chats ADD COLUMN timer_event TEXT;
    ALTER TABLE messages ADD COLUMN expires_at INTEGER;
    CREATE INDEX messages_expiring ON messages (expires_at) WHERE expires_at IS NOT NULL;
    ALTER TABLE history_chats ADD COLUMN expires_at INTEGER;
    CREATE INDEX history_chats_expiring ON history_chats (expires_at) WHERE expires_at IS NOT NULL;";

/// The authenticated envelope id breaks ties between changes in the same millisecond.
pub fn set(
    conn: &Connection,
    chat_id: &str,
    seconds: Option<u32>,
    at: u64,
    event: &str,
) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "UPDATE chats SET timer = ?2, timer_at = ?3, timer_event = ?4
             WHERE id = ?1 AND (timer_at IS NULL OR (timer_at, timer_event) < (?3, ?4))",
        )?
        .execute(params![chat_id, seconds, sql_uint(at)?, event])?
        != 0)
}

pub fn last_at(conn: &Connection, chat_id: &str) -> Result<Option<u64>, StoreError> {
    Ok(conn
        .prepare_cached("SELECT timer_at FROM chats WHERE id = ?1")?
        .query_row([chat_id], |row| read_optional_uint(row, 0))
        .optional()?
        .flatten())
}

/// Take the oldest deadlines first, retaining that order within and across chat batches.
pub fn due(conn: &Connection, now: u64) -> Result<Vec<(String, Vec<String>)>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT chat_id, id FROM messages WHERE expires_at <= ?1
         ORDER BY expires_at, rowid LIMIT 500",
    )?;
    let mut rows = statement.query([sql_uint(now)?])?;
    let mut positions = HashMap::<String, usize>::new();
    let mut batches: Vec<(String, Vec<String>)> = Vec::new();
    while let Some(row) = rows.next()? {
        let chat_id: &str = row.get_ref(0)?.as_str().map_err(|_| StoreError::Db)?;
        let id: String = row.get(1)?;
        if let Some(&position) = positions.get(chat_id) {
            batches[position].1.push(id);
        } else {
            positions.insert(chat_id.to_owned(), batches.len());
            batches.push((chat_id.to_owned(), vec![id]));
        }
    }
    Ok(batches)
}

/// A queued original may reach the send loop before the next sweep.
pub fn message_due(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
    now_ms: u64,
) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT 1 FROM messages WHERE chat_id = ?1 AND id = ?2 AND expires_at <= ?3",
        )?
        .exists(params![chat_id, message_id, sql_uint(now_ms)?])?)
}

pub fn next(conn: &Connection) -> Result<Option<u64>, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT expires_at FROM messages WHERE expires_at IS NOT NULL ORDER BY expires_at LIMIT 1",
        )?
        .query_row([], |row| read_uint(row, 0))
        .optional()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outcome::ChatKind;
    use crate::store::{chats, messages, schema};
    use messages::{Message, State, Stored, System};

    fn store(ids: &[&str]) -> Result<Connection, StoreError> {
        let mut conn = Connection::open_in_memory()?;
        schema::migrate(&mut conn)?;
        for id in ids {
            chats::insert(
                &conn,
                &chats::NewChat {
                    id,
                    mls_group_id: id.as_bytes(),
                    group_id: Some(id),
                    peer_identity: None,
                    name_from_invite: None,
                    kind: ChatKind::Group,
                },
                0,
            )?;
        }
        Ok(conn)
    }

    fn live(conn: &Connection, id: &str, at: u64) -> Result<Stored, StoreError> {
        messages::insert(
            conn,
            "chat",
            Message {
                id: id.into(),
                mine: false,
                text: "text".into(),
                at,
                state: State::Received,
                system: None,
                sender: None,
                reply_to: None,
                forwarded: false,
                mentions_me: false,
                edited_at: None,
                edit_event: None,
                retracted: false,
                expires_at: None,
            },
        )?
        .ok_or(StoreError::Db)
    }

    #[test]
    fn timer_changes_converge_regardless_of_arrival_order() -> Result<(), StoreError> {
        let conn = store(&["chat", "other"])?;
        assert_eq!(last_at(&conn, "chat")?, None);
        assert!(set(&conn, "chat", Some(5), 0, "z")?);
        assert!(set(&conn, "chat", Some(3), 10, "a")?);
        assert!(set(&conn, "chat", None, 10, "b")?);
        assert!(set(&conn, "other", None, 10, "b")?);
        for chat in ["chat", "other"] {
            assert!(!set(&conn, chat, Some(5), 9, "z")?);
            assert!(!set(&conn, chat, Some(3), 10, "a")?);
            assert!(!set(&conn, chat, Some(3), 10, "b")?);
            assert_eq!(last_at(&conn, chat)?, Some(10));
            assert_eq!(
                chats::by_id(&conn, chat)?.ok_or(StoreError::Db)?.timer,
                None
            );
        }
        Ok(())
    }

    #[test]
    fn expiry_is_frozen_for_live_messages_and_never_set_for_system_lines() -> Result<(), StoreError>
    {
        let conn = store(&["chat"])?;
        let before = live(&conn, "before", 50)?;
        set(&conn, "chat", Some(2), 90, "on")?;
        let timed = live(&conn, "timed", 100)?;
        let line = messages::system_line(&conn, "chat", System::Rejoined, 110)?;
        set(&conn, "chat", None, 120, "off")?;
        let after = live(&conn, "after", 130)?;
        assert_eq!(timed.message.expires_at, Some(2_100));
        for (stored, expected) in [
            (before, None),
            (timed, Some(2_100)),
            (line, None),
            (after, None),
        ] {
            let id = stored.message.id;
            let persisted = messages::get(&conn, "chat", &id)?.ok_or(StoreError::Db)?;
            assert_eq!(persisted.message.expires_at, expected);
        }
        assert_eq!(next(&conn)?, Some(2_100));
        assert!(due(&conn, 2_099)?.is_empty());
        assert!(!message_due(&conn, "chat", "timed", 2_099)?);
        assert!(message_due(&conn, "chat", "timed", 2_100)?);
        assert!(!message_due(&conn, "chat", "before", 2_100)?);
        assert_eq!(
            due(&conn, 2_100)?,
            vec![(String::from("chat"), vec![String::from("timed")])]
        );
        Ok(())
    }

    #[test]
    fn archive_promotion_retains_the_original_expiry_including_null() -> Result<(), StoreError> {
        let conn = store(&["chat"])?;
        conn.execute_batch(
            "INSERT INTO messages (rowid, chat_id, id, mine, text, at, state, expires_at) VALUES
                (-2, 'chat', 'untimed', 0, 'archived', 40, 'received', NULL),
                (-1, 'chat', 'timed', 0, 'archived', 50, 'received', 2050);",
        )?;
        set(&conn, "chat", Some(10), 90, "on")?;
        for (id, expected) in [("untimed", None), ("timed", Some(2_050))] {
            let promoted = live(&conn, id, 100)?;
            assert!(promoted.rowid > 0);
            assert_eq!(promoted.message.expires_at, expected);
        }
        assert_eq!(
            due(&conn, 20_000)?,
            vec![(String::from("chat"), vec![String::from("timed")])]
        );
        Ok(())
    }

    #[test]
    fn due_batches_start_with_the_oldest_and_stop_at_500_rows() -> Result<(), StoreError> {
        let conn = store(&["chat", "other"])?;
        conn.execute_batch(
            "WITH RECURSIVE n(i) AS (VALUES (501) UNION ALL SELECT i - 1 FROM n WHERE i > 1)
             INSERT INTO messages (chat_id, id, mine, text, at, state, expires_at)
             SELECT CASE WHEN i = 1 THEN 'other' ELSE 'chat' END,
                    CAST(i AS TEXT), 0, 'text', 0, 'received', i FROM n;",
        )?;
        let batches = due(&conn, 501)?;
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0], (String::from("other"), vec![String::from("1")]));
        assert_eq!(
            batches[1],
            (
                String::from("chat"),
                (2..=500).map(|i| i.to_string()).collect::<Vec<_>>()
            )
        );
        Ok(())
    }
}
