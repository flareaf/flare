//! Exact media addresses and chronological navigation (wireframe 9.4;
//! docs/guidelines/app.md F6, envelopes.md E2).

use super::{MediaAddress, MediaView, view};
use crate::store::{
    StoreError,
    history::rows::tests::{OTHER_GROUP, chat, store},
};
use rusqlite::{Connection, params};

fn message(
    conn: &Connection,
    chat_id: &str,
    id: &str,
    at: i64,
    attachment_indexes: &[u32],
) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO messages (chat_id, id, mine, text, at, state)
         VALUES (?1, ?2, 0, ?2, ?3, 'received')",
        params![chat_id, id, at],
    )?;
    let mut attachment = conn.prepare_cached(
        "INSERT INTO attachments (chat_id, message_id, idx, at, media_type,
                                   name, size, key, digest, sealed_len, state)
         VALUES (?1, ?2, ?3, ?4, 'application/pdf', 'file.pdf', 42,
                 zeroblob(32), zeroblob(32), 128, 'remote')",
    )?;
    for index in attachment_indexes {
        attachment.execute(params![chat_id, id, index, at])?;
    }
    Ok(())
}

fn address(message_id: &str, index: u32) -> Option<MediaAddress> {
    Some(MediaAddress {
        message_id: message_id.to_owned(),
        index,
    })
}

#[test]
fn gallery_uses_local_file_order_and_stable_chronological_boundaries() -> Result<(), StoreError> {
    let conn = store()?;
    message(&conn, "local", "later", 20, &[7])?;
    message(&conn, "local", "second", 10, &[4, 1])?;
    message(&conn, "local", "first", 10, &[8, 2])?;
    chat(&conn, "other", Some(OTHER_GROUP), "person", "active")?;
    message(&conn, "other", "second", 10, &[3])?;

    for (id, index, before, after) in [
        ("first", 2, None, address("first", 8)),
        ("first", 8, address("first", 2), address("second", 1)),
        ("second", 1, address("first", 8), address("second", 4)),
        ("second", 4, address("second", 1), address("later", 7)),
        ("later", 7, address("second", 4), None),
    ] {
        let MediaView::Ok {
            message,
            previous,
            next,
        } = view(&conn, "local", id, index, 100, &[0; 32])?
        else {
            return Err(StoreError::Db);
        };
        assert_eq!(message.id, id);
        assert_eq!(message.text, id);
        assert_eq!(previous, before);
        assert_eq!(next, after);
    }
    assert_eq!(
        view(&conn, "local", "second", 3, 100, &[0; 32])?,
        MediaView::NotFound
    );
    Ok(())
}

#[test]
fn gallery_hides_due_retracted_system_and_forgotten_rows_before_cleanup() -> Result<(), StoreError>
{
    let conn = store()?;
    for (at, id) in ["first", "due", "retracted", "system", "forgotten", "last"]
        .into_iter()
        .enumerate()
    {
        message(&conn, "local", id, at as i64, &[0])?;
    }
    conn.execute_batch(
        "UPDATE messages SET expires_at = 100 WHERE id = 'due';
         UPDATE messages SET retracted = 1 WHERE id = 'retracted';
         UPDATE messages SET system = '{\"kind\":\"removed\"}' WHERE id = 'system';
         INSERT INTO forgotten (id, at) VALUES ('forgotten', 100);",
    )?;
    for id in ["due", "retracted", "system", "forgotten"] {
        assert_eq!(
            view(&conn, "local", id, 0, 100, &[0; 32])?,
            MediaView::NotFound
        );
    }
    for (id, before, after) in [
        ("first", None, address("last", 0)),
        ("last", address("first", 0), None),
    ] {
        let MediaView::Ok { previous, next, .. } = view(&conn, "local", id, 0, 100, &[0; 32])?
        else {
            return Err(StoreError::Db);
        };
        assert_eq!(previous, before);
        assert_eq!(next, after);
    }
    conn.execute(
        "UPDATE chats SET state = 'superseded' WHERE id = 'local'",
        [],
    )?;
    assert_eq!(
        view(&conn, "local", "last", 0, 100, &[0; 32])?,
        MediaView::NotFound
    );
    Ok(())
}
