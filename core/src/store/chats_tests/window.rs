//! Bounded windows over imported and live rows, and reads bounded by the
//! exact row seen (docs/guidelines/app.md F3, F6; envelopes.md E2).

use rusqlite::{Connection, params};

use super::{store, wire};
use crate::store::chats::{by_id, first_unread, listed_by_id};
use crate::store::messages::{self, Cursor, Seek, Stored, System, visible, window};
use crate::store::{StoreError, reads};

const NOW: u64 = 1_000;

fn row(conn: &Connection, id: &str) -> Result<Stored, StoreError> {
    messages::get(conn, "c", id)?.ok_or(StoreError::Db)
}

fn ids(rows: &[Stored]) -> Vec<String> {
    rows.iter().map(|row| row.message.id.clone()).collect()
}

/// Follows one direction to its end, checking every page's size and edges.
fn walk(conn: &Connection, mut seek: Seek, older: bool) -> Result<Vec<String>, StoreError> {
    let mut seen = Vec::new();
    loop {
        let slice = window(conn, "c", seek, 3, NOW)?;
        assert!(slice.rows.len() <= 3);
        let mut page = ids(&slice.rows);
        let next = if older { slice.older } else { slice.newer };
        if older {
            page.append(&mut seen);
            seen = page;
        } else {
            seen.append(&mut page);
        }
        match next {
            Some(cursor) if older => seek = Seek::Before(cursor),
            Some(cursor) => seek = Seek::After(cursor),
            None => return Ok(seen),
        }
    }
}

#[test]
fn window_edges_survive_import_and_deletion() -> Result<(), StoreError> {
    // Sent times are shuffled, in the past and future; only arrival orders.
    let live = [
        ("m0", 50),
        ("m1", 9_000),
        ("m2", 90),
        ("m3", 30),
        ("m4", 70),
    ];
    let conn = store(&live.map(|(id, at)| (id, at, false)))?;
    for (rowid, id, at) in [(-3, "a0", 5_000), (-2, "a1", 1), (-1, "a2", 40)] {
        conn.execute(
            "INSERT INTO messages (rowid, chat_id, id, mine, text, at, state)
             VALUES (?1, 'c', ?2, 0, ?2, ?3, 'received')",
            params![rowid, id, at],
        )?;
    }
    // A due row and an unknown kind never fill a slot or end a page.
    let due = messages::system_line(&conn, "c", System::Reset, 1)?;
    conn.execute(
        "UPDATE messages SET system = NULL, text = 'due', expires_at = ?2 WHERE id = ?1",
        params![due.message.id, NOW as i64],
    )?;
    let future = messages::system_line(&conn, "c", System::Reset, 1)?;
    conn.execute(
        r#"UPDATE messages SET system = '{"kind":"future"}' WHERE id = ?1"#,
        [&future.message.id],
    )?;
    for (id, at) in [("m5", 20), ("m6", 60)] {
        conn.execute(
            "INSERT INTO messages (chat_id, id, mine, text, at, state)
             VALUES ('c', ?1, 1, ?1, ?2, 'sent')",
            params![id, at],
        )?;
    }
    let all = ["a0", "a1", "a2", "m0", "m1", "m2", "m3", "m4", "m5", "m6"];
    assert_eq!(walk(&conn, Seek::Latest, true)?, all);
    assert_eq!(
        walk(
            &conn,
            Seek::After(Cursor::parse("-4").ok_or(StoreError::Db)?),
            false
        )?,
        all
    );

    // Pivot once, (limit - 1) / 2 older, the rest newer; unused room moves.
    let around = |id: &str, limit| -> Result<_, StoreError> {
        let slice = window(&conn, "c", Seek::Around(row(&conn, id)?), limit, NOW)?;
        Ok((
            ids(&slice.rows),
            slice.older.is_some(),
            slice.newer.is_some(),
        ))
    };
    assert_eq!(
        around("m2", 4)?,
        (
            vec!["m1".into(), "m2".into(), "m3".into(), "m4".into()],
            true,
            true
        )
    );
    assert_eq!(around("a0", 4)?.0, ["a0", "a1", "a2", "m0"]);
    assert_eq!(
        around("m6", 3)?,
        (vec!["m4".into(), "m5".into(), "m6".into()], true, false)
    );
    assert_eq!(around("m3", 1)?, (vec!["m3".into()], true, true));

    // A page's edge survives the deletion of the row it was taken from.
    let page = window(
        &conn,
        "c",
        Seek::Before(Cursor::of(&row(&conn, "m4")?)),
        2,
        NOW,
    )?;
    assert_eq!(ids(&page.rows), ["m2", "m3"]);
    let (older, newer) = (
        page.older.ok_or(StoreError::Db)?,
        page.newer.ok_or(StoreError::Db)?,
    );
    conn.execute("DELETE FROM messages WHERE id IN ('m1', 'm3')", [])?;
    let next = window(&conn, "c", Seek::After(newer), 2, NOW)?;
    assert_eq!(ids(&next.rows), ["m4", "m5"]);
    assert_eq!(
        next.older.map(Cursor::text),
        Some(Cursor::of(&row(&conn, "m4")?).text())
    );
    let prior = window(&conn, "c", Seek::Before(older), 2, NOW)?;
    assert_eq!(ids(&prior.rows), ["a2", "m0"]);
    assert!(prior.newer.is_some());
    // An empty page ends its own direction and still offers the other.
    let start = window(
        &conn,
        "c",
        Seek::Before(Cursor::of(&row(&conn, "a0")?)),
        2,
        NOW,
    )?;
    assert!(start.rows.is_empty() && start.older.is_none());
    let back = window(
        &conn,
        "c",
        Seek::After(start.newer.ok_or(StoreError::Db)?),
        1,
        NOW,
    )?;
    assert_eq!(ids(&back.rows), ["a0"]);
    let end = window(
        &conn,
        "c",
        Seek::After(Cursor::of(&row(&conn, "m6")?)),
        2,
        NOW,
    )?;
    assert!(end.rows.is_empty() && end.newer.is_none() && end.older.is_some());
    // Imported, due and unknown rows are never unread or a first unread.
    let first = first_unread(&conn, "c", NOW)?.map(|row| row.message.id);
    assert_eq!(first.as_deref(), Some("m0"));
    assert_eq!(by_id(&conn, "c")?.map(|chat| chat.unread), Some(3));
    Ok(())
}

#[test]
fn seen_call_lines_are_local_and_bounded() -> Result<(), StoreError> {
    let a = wire("a");
    let conn = store(&[(&a, 1, false)])?;
    let call = |at| messages::system_line(&conn, "c", System::CallMissed { video: false }, at);
    let first_call = call(2)?;
    conn.execute(
        "INSERT INTO messages (chat_id, id, mine, text, at, state)
         VALUES ('c', 'b', 0, 'b', 3, 'received')",
        [],
    )?;
    let last_call = call(4)?;
    let unread =
        || -> Result<u32, StoreError> { Ok(by_id(&conn, "c")?.map_or(u32::MAX, |c| c.unread)) };
    let first = || -> Result<_, StoreError> {
        Ok(first_unread(&conn, "c", NOW)?.map(|row| row.message.id))
    };
    assert_eq!((unread()?, first()?), (4, Some(a.clone())));

    let seen = reads::through(&conn, "c", row(&conn, &a)?.rowid, NOW)?;
    let advance = seen.advance.ok_or(StoreError::Db)?;
    assert_eq!(
        (advance.message_id.as_str(), advance.received_id.as_deref()),
        (a.as_str(), Some(a.as_str()))
    );
    // A missed-call-only range reads locally, with no sync or receipt target.
    let seen = reads::through(&conn, "c", first_call.rowid, NOW)?;
    assert!(seen.moved && seen.advance.is_none());
    assert_eq!((unread()?, first()?), (2, Some("b".into())));

    // A row that falls due in flight is not a target and reads nothing else.
    conn.execute(
        "UPDATE messages SET expires_at = ?1 WHERE id = 'b'",
        [NOW as i64],
    )?;
    assert!(visible(&conn, "c", "b", NOW)?.is_none());
    assert!(visible(&conn, "c", "b", NOW - 1)?.is_some());
    assert_eq!(first()?, Some(last_call.message.id.clone()));
    let at_b = reads::through(&conn, "c", row(&conn, "b")?.rowid, NOW)?;
    assert!(at_b.advance.is_none());
    assert_eq!(first()?, Some(last_call.message.id.clone()));
    let seen = reads::through(&conn, "c", last_call.rowid, NOW)?;
    assert!(seen.moved && seen.advance.is_none());
    assert_eq!(first()?, None);
    // An older or archived position is idempotent.
    let again = reads::through(&conn, "c", first_call.rowid, NOW)?;
    assert!(!again.moved && again.advance.is_none());
    assert!(!reads::through(&conn, "c", -5, NOW)?.moved);
    Ok(())
}

#[test]
fn one_cutoff_per_snapshot_agrees_on_count_first_unread_rows_and_last() -> Result<(), StoreError> {
    let conn = store(&[("kept", 1, false), ("fading", 2, false)])?;
    conn.execute(
        "UPDATE messages SET expires_at = ?1 WHERE id = 'fading'",
        [NOW as i64],
    )?;
    let snapshot = |now: u64| -> Result<_, StoreError> {
        let chat = listed_by_id(&conn, "c", now)?.ok_or(StoreError::Db)?;
        let first = first_unread(&conn, "c", now)?.map(|row| row.message.id);
        let rows = ids(&window(&conn, "c", Seek::Latest, 10, now)?.rows);
        let last = chat.last.map(|last| last.text);
        Ok((chat.unread, first, rows, last))
    };
    // Every projection of one snapshot uses its own cutoff, not a clock.
    let before = snapshot(NOW - 1)?;
    assert_eq!(before.0, 2);
    assert_eq!(before.1.as_deref(), Some("kept"));
    assert_eq!(before.2, ["kept", "fading"]);
    assert_eq!(before.3.as_deref(), Some("fading"));
    reads::mark_read_through(&conn, "c", "kept")?;
    let at = snapshot(NOW)?;
    assert_eq!((at.0, at.1, at.2), (0, None, vec!["kept".to_owned()]));
    assert_eq!(at.3.as_deref(), Some("kept"));
    let still = snapshot(NOW - 1)?;
    assert_eq!((still.0, still.1.as_deref()), (1, Some("fading")));
    Ok(())
}

#[test]
fn marking_an_odd_id_announces_the_valid_row_before_it() -> Result<(), StoreError> {
    let a = wire("a");
    // The receive path stores a sender's odd envelope id as given.
    let conn = store(&[(&a, 1, false), ("odd b", 2, false), ("odd mine", 3, true)])?;
    let seen = reads::through(&conn, "c", row(&conn, "odd mine")?.rowid, NOW)?;
    let advance = seen.advance.ok_or(StoreError::Db)?;
    // B is read here; siblings and the sender hear of A, which they accept.
    assert!(seen.moved);
    assert_eq!(
        (advance.message_id.as_str(), advance.received_id.as_deref()),
        (a.as_str(), Some(a.as_str()))
    );
    assert_eq!(by_id(&conn, "c")?.map(|chat| chat.unread), Some(0));
    Ok(())
}
