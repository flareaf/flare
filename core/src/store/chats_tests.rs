//! Arrival order, paging and the read marker of store/chats.rs, on an in-memory store
//! (docs/guidelines/app.md F6).

use rusqlite::{Connection, params};

use super::{NewChat, by_id, insert};
use crate::store::messages::{self, Cursor, Message, State, System, page};
use crate::store::{StoreError, reads, receipts, schema};

#[path = "chats_tests/window.rs"]
mod window;

fn store(messages: &[(&str, u64, bool)]) -> Result<Connection, StoreError> {
    let mut conn = Connection::open_in_memory()?;
    schema::migrate(&mut conn)?;
    let (id, mls_group_id, group_id) = ("c", b"g".as_slice(), Some("g"));
    let (peer_identity, name_from_invite) = (None, None);
    let chat = NewChat {
        id,
        mls_group_id,
        group_id,
        peer_identity,
        name_from_invite,
        kind: crate::outcome::ChatKind::Person,
    };
    insert(&conn, &chat, 0)?;
    for &(id, at, mine) in messages {
        let state = if mine { State::Sent } else { State::Received };
        let (id, text) = (id.to_owned(), id.to_owned());
        messages::insert(
            &conn,
            "c",
            Message {
                id,
                mine,
                text,
                at,
                state,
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
        )?;
    }
    Ok(conn)
}

/// A wire-valid id for a test name, as a sibling or sender would accept.
pub(super) fn wire(name: &str) -> String {
    let mut bytes = [0u8; 16];
    bytes[..name.len()].copy_from_slice(name.as_bytes());
    crate::codec::b64url(&bytes)
}

fn ids(conn: &Connection, before: Option<Cursor>) -> Result<(Vec<String>, bool), StoreError> {
    let (stored, more) = page(conn, "c", before, 2)?;
    Ok((stored.into_iter().map(|s| s.message.id).collect(), more))
}

#[test]
fn pages_run_in_arrival_order() -> Result<(), StoreError> {
    let rows = [
        ("a", 4, false),
        ("b", 3, false),
        ("c", 2, false),
        ("d", 1, false),
    ];
    let conn = store(&rows)?;
    assert_eq!(ids(&conn, None)?, (vec!["c".into(), "d".into()], true));
    let (newest, _) = page(&conn, "c", None, 1)?;
    let before = Cursor::parse(&Cursor::of(&newest[0]).text());
    assert_eq!(ids(&conn, before)?, (vec!["b".into(), "c".into()], true));
    let before = Cursor::parse(&(newest[0].rowid - 1).to_string());
    assert_eq!(ids(&conn, before)?, (vec!["a".into(), "b".into()], false));
    assert!(Cursor::parse("x").is_none());
    Ok(())
}

/// A reply from a device whose clock runs behind still follows my message.
#[test]
fn a_reply_with_an_earlier_clock_follows_my_queued_message() -> Result<(), StoreError> {
    let conn = store(&[("mine", 5_000, true), ("reply", 1_000, false)])?;
    assert_eq!(
        ids(&conn, None)?,
        (vec!["mine".into(), "reply".into()], false)
    );
    let last = by_id(&conn, "c")?.and_then(|chat| chat.last);
    assert_eq!(
        last.map(|last| (last.text, last.mine)),
        Some(("reply".into(), false))
    );
    Ok(())
}

#[test]
fn reading_moves_the_marker_and_counts_only_received() -> Result<(), StoreError> {
    let (a, b, c) = (wire("a"), wire("b"), wire("c"));
    let conn = store(&[(&a, 1, false), (&b, 2, true), (&c, 3, false)])?;
    let unread = || -> Result<u32, StoreError> {
        Ok(by_id(&conn, "c")?.map_or(u32::MAX, |chat| chat.unread))
    };
    assert_eq!(unread()?, 2);
    assert!(crate::store::reads::advance(&conn, "c")?.is_some());
    assert_eq!(unread()?, 0);
    assert!(crate::store::reads::advance(&conn, "c")?.is_none());
    // A message stored later is unread even when its clock is older.
    let (id, text, state) = (wire("d"), "d".to_owned(), State::Received);
    messages::insert(
        &conn,
        "c",
        Message {
            id,
            mine: false,
            text,
            at: 0,
            state,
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
    )?;
    assert_eq!(unread()?, 1);
    Ok(())
}

#[test]
fn system_lines_are_never_unread_or_last() -> Result<(), StoreError> {
    let text = wire("text");
    let conn = store(&[(&text, 1, false)])?;
    messages::system_line(&conn, "c", System::Reset, 2)?;
    conn.execute(
        r#"UPDATE messages SET system = '{"kind":"future"}' WHERE text = ''"#,
        [],
    )?;
    let chat = by_id(&conn, "c")?.ok_or(StoreError::Db)?;
    assert_eq!(chat.unread, 1);
    assert_eq!(chat.last.ok_or(StoreError::Db)?.text, text);
    assert!(crate::store::reads::advance(&conn, "c")?.is_some());
    messages::system_line(&conn, "c", System::Rejoined, 3)?;
    assert!(crate::store::reads::advance(&conn, "c")?.is_none());
    assert_eq!(page(&conn, "c", None, 2)?.0.len(), 2);
    Ok(())
}

#[test]
fn own_read_markers_use_exact_non_system_targets_and_do_not_regress() -> Result<(), StoreError> {
    let (first, second, sent) = (wire("first"), wire("second"), wire("sent"));
    let conn = store(&[(&first, 3, false), (&second, 1, false), (&sent, 2, true)])?;
    conn.execute(
        "INSERT INTO chats (id, mls_group_id, created_at, updated_at) VALUES ('other', x'02', 0, 0)",
        [],
    )?;
    let system = messages::system_line(&conn, "c", System::Reset, 4)?;
    assert!(!reads::mark_read_through(&conn, "c", "unknown")?);
    assert!(!reads::mark_read_through(&conn, "other", &sent)?);
    assert!(!reads::mark_read_through(&conn, "c", &system.message.id)?);
    assert!(reads::mark_read_through(&conn, "c", &first)?);
    assert_eq!(by_id(&conn, "c")?.ok_or(StoreError::Db)?.unread, 1);
    let advanced = reads::advance(&conn, "c")?.ok_or(StoreError::Db)?;
    assert_eq!(advanced.message_id, sent);
    assert_eq!(advanced.received_id, Some(second.clone()));
    assert!(!reads::mark_read_through(&conn, "c", &second)?);
    assert!(reads::advance(&conn, "c")?.is_none());
    assert_eq!(by_id(&conn, "c")?.ok_or(StoreError::Db)?.unread, 0);
    Ok(())
}

#[test]
fn receipts_aggregate_only_current_people_and_ignore_unknown_or_regressive_targets()
-> Result<(), StoreError> {
    let conn = store(&[("first", 1, true), ("last", 2, true)])?;
    conn.execute(
        "INSERT INTO chats (id, mls_group_id, created_at, updated_at) VALUES ('other', x'02', 0, 0)",
        [],
    )?;
    let me = [1u8; 32];
    let ben = [2u8; 32];
    let cy = [3u8; 32];
    let agent = [4u8; 32];
    let departed = [5u8; 32];
    for (key, kind, left_at) in [
        (me, "person", None),
        (ben, "person", None),
        (cy, "person", None),
        (agent, "agent", None),
        (departed, "person", Some(1)),
    ] {
        conn.execute(
            "INSERT INTO members (chat_id, identity, kind, admin, left_at)
             VALUES ('c', ?1, ?2, 0, ?3)",
            params![key.as_slice(), kind, left_at],
        )?;
    }
    let readers = receipts::group_readers(&conn, "c", &me)?;
    let system = messages::system_line(&conn, "c", System::Reset, 3)?;
    assert!(!receipts::record(&conn, "c", &ben, "unknown", 99)?);
    assert!(!receipts::record(&conn, "other", &ben, "last", 99)?);
    assert!(!receipts::record(&conn, "c", &ben, &system.message.id, 99)?);
    assert!(!receipts::record(&conn, "c", &ben, "last", u64::MAX)?);
    assert_eq!(receipts::read_through(&conn, "c", &[])?, None);
    assert!(receipts::record(&conn, "c", &ben, "last", 20)?);
    assert_eq!(receipts::read_through(&conn, "c", &readers)?, None);
    assert!(receipts::record(&conn, "c", &cy, "first", 10)?);
    assert!(receipts::record(&conn, "c", &departed, "first", 99)?);
    assert!(!receipts::record(&conn, "c", &ben, "first", 99)?);
    assert!(!receipts::record(&conn, "c", &ben, "last", 99)?);
    let first = messages::get(&conn, "c", "first")?.ok_or(StoreError::Db)?;
    assert_eq!(
        receipts::read_through(&conn, "c", &readers)?,
        Some((first.rowid, 20))
    );
    assert!(receipts::record(&conn, "c", &cy, "last", 30)?);
    let last = messages::get(&conn, "c", "last")?.ok_or(StoreError::Db)?;
    assert_eq!(
        receipts::read_through(&conn, "c", &readers)?,
        Some((last.rowid, 30))
    );
    Ok(())
}

#[test]
fn a_deleted_receipt_target_does_not_cover_its_successor() -> Result<(), StoreError> {
    let conn = store(&[("old", 1, true)])?;
    let ben = [2u8; 32];
    assert!(receipts::record(&conn, "c", &ben, "old", 2)?);
    let mut next = messages::get(&conn, "c", "old")?
        .ok_or(StoreError::Db)?
        .message;
    conn.execute(
        "DELETE FROM messages WHERE chat_id = 'c' AND id = 'old'",
        [],
    )?;
    next.id = "new".into();
    let next = messages::insert(&conn, "c", next)?.ok_or(StoreError::Db)?;
    let (through, _) = receipts::read_through(&conn, "c", &[ben])?.ok_or(StoreError::Db)?;
    assert!(through < next.rowid);
    Ok(())
}

#[test]
fn receipt_events_cover_only_the_newest_eligible_messages_in_the_range() -> Result<(), StoreError> {
    let ids: Vec<_> = (0..56).map(|index| format!("message-{index}")).collect();
    let fixture: Vec<_> = ids
        .iter()
        .map(|id| (id.as_str(), 1, true))
        .chain([("received", 1, false)])
        .collect();
    let conn = store(&fixture)?;
    messages::set_state(&conn, "c", &ids[53], State::Sending)?;
    conn.execute(
        "UPDATE messages SET retracted = 1 WHERE chat_id = 'c' AND id = ?1",
        [&ids[52]],
    )?;
    let range_end = messages::get(&conn, "c", &ids[54])?.ok_or(StoreError::Db)?;
    let read = messages::newly_read(&conn, "c", 0, range_end.rowid)?;
    let actual: Vec<_> = read.iter().map(|row| row.message.id.as_str()).collect();
    let expected: Vec<_> = ids[3..52]
        .iter()
        .chain([&ids[54]])
        .map(String::as_str)
        .collect();
    assert_eq!(actual, expected);
    let range_start = messages::get(&conn, "c", &ids[50])?.ok_or(StoreError::Db)?;
    let recent = messages::newly_read(&conn, "c", range_start.rowid, range_end.rowid)?;
    let actual: Vec<_> = recent.iter().map(|row| row.message.id.as_str()).collect();
    assert_eq!(actual, [ids[51].as_str(), ids[54].as_str()]);
    Ok(())
}
