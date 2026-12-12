//! Search backfill and timeline changes (docs/guidelines/envelopes.md E2; wireframe 9.7).

use rusqlite::{Connection, OptionalExtension};

use super::{MIGRATIONS, migrate};
use crate::store::{StoreError, search};

fn hit(conn: &Connection, term: &str) -> Result<Option<i64>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT rowid FROM messages_fts WHERE messages_fts MATCH ?1",
            [term],
            |row| row.get(0),
        )
        .optional()?)
}

fn seed(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch(
        "INSERT INTO chats (id, mls_group_id, created_at, updated_at) VALUES ('c', x'01', 0, 0);
         INSERT INTO messages (rowid, chat_id, id, mine, text, at, state, system, retracted) VALUES
           (-4, 'c', 'archive', 0, 'Café', 0, 'received', NULL, 0),
           (1, 'c', 'system', 0, 'systemterm', 0, 'received', '{}', 0),
           (2, 'c', 'retracted', 0, 'retractedterm', 0, 'received', NULL, 1),
           (3, 'c', 'empty', 0, '', 0, 'received', NULL, 0);",
    )?;
    Ok(())
}

#[test]
fn the_index_is_backfilled_from_stored_messages() -> Result<(), StoreError> {
    let mut conn = Connection::open_in_memory()?;
    let version = MIGRATIONS
        .iter()
        .position(|migration| *migration == search::MIGRATION)
        .ok_or(StoreError::Db)?;
    for migration in &MIGRATIONS[..version] {
        conn.execute_batch(migration)?;
    }
    seed(&conn)?;
    conn.pragma_update(None, "user_version", version as i64)?;
    migrate(&mut conn)?;

    assert_eq!(hit(&conn, "cafe*")?, Some(-4));
    assert_eq!(hit(&conn, "systemterm OR retractedterm")?, None);
    Ok(())
}

#[test]
fn an_edited_or_deleted_message_leaves_no_stale_hits() -> Result<(), StoreError> {
    let mut conn = Connection::open_in_memory()?;
    migrate(&mut conn)?;
    seed(&conn)?;
    assert_eq!(hit(&conn, "cafe")?, Some(-4));
    assert_eq!(hit(&conn, "systemterm OR retractedterm")?, None);

    conn.execute(
        "UPDATE messages SET text = 'espresso' WHERE id = 'archive'",
        [],
    )?;
    assert_eq!(hit(&conn, "cafe")?, None);
    assert_eq!(hit(&conn, "espresso")?, Some(-4));

    conn.execute("UPDATE messages SET retracted = 1 WHERE id = 'archive'", [])?;
    assert_eq!(hit(&conn, "espresso")?, None);

    conn.execute(
        "UPDATE messages SET text = 'newlyvisible' WHERE id = 'empty'",
        [],
    )?;
    assert_eq!(hit(&conn, "newlyvisible")?, Some(3));
    conn.execute("DELETE FROM messages WHERE id = 'empty'", [])?;
    assert_eq!(hit(&conn, "newlyvisible")?, None);
    Ok(())
}
