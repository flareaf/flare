//! Dispatch evidence for a person's text, and the compare-and-replace that
//! trusts only it (docs/guidelines/delivery.md D15–D17; envelopes.md E1).

use std::path::Path;

use super::*;
use crate::store::{Store, outbox};

fn store() -> Result<Store, StoreError> {
    let store = Store::open(Path::new(":memory:"), &[7; 32])?;
    store.conn().execute_batch(
        "INSERT INTO account(id, name, cell_host, created_at) VALUES (1, 'Ana', 'example.test', 1);
         INSERT INTO chats(id, group_id, mls_group_id, created_at, updated_at, kind)
             VALUES ('room', 'room@example.test', x'01', 1, 1, 'group');
         INSERT INTO messages(rowid, chat_id, id, mine, text, at, state) VALUES
             (1, 'room', 'm-1', 1, 'old words', 100, 'sending');",
    )?;
    Ok(store)
}

/// A queued, tracked text and its entry's sequence number.
fn queued(conn: &Connection) -> Result<i64, StoreError> {
    outbox::queue_message(conn, "room", Some("m-1"), b"old bytes", 1)?;
    track(conn, "room", "m-1")?;
    outbox::for_message(conn, "room", "m-1")?
        .map(|entry| entry.seq)
        .ok_or(StoreError::Db)
}

fn failed(conn: &Connection, seq: i64) -> Result<(), StoreError> {
    outbox::fail(conn, seq)?;
    conn.execute("UPDATE messages SET state = 'failed' WHERE id = 'm-1'", [])?;
    Ok(())
}

fn retried(conn: &Connection, seq: i64) -> Result<(), StoreError> {
    outbox::retry(conn, seq, 2)?;
    conn.execute("UPDATE messages SET state = 'sending' WHERE id = 'm-1'", [])?;
    Ok(())
}

#[test]
fn only_a_clean_first_refusal_keeps_a_text_provably_unaccepted() -> Result<(), StoreError> {
    let db = store()?;
    let conn = db.conn();
    let seq = queued(conn)?;
    assert_eq!(state(conn, seq)?, Some(Dispatch::Never));
    // Sending, not failed: never replaceable, whatever its record says.
    assert!(revisable(conn, "room", "m-1")?.is_none());
    // A local failure before any post may leave.
    failed(conn, seq)?;
    assert!(revisable(conn, "room", "m-1")?.is_some());
    // A failed entry is not marked as posting.
    begin(conn, seq)?;
    assert_eq!(state(conn, seq)?, Some(Dispatch::Never));

    retried(conn, seq)?;
    begin(conn, seq)?;
    assert_eq!(state(conn, seq)?, Some(Dispatch::Posting));
    answered(conn, seq, true)?;
    failed(conn, seq)?;
    assert_eq!(state(conn, seq)?, Some(Dispatch::Refused));
    assert!(revisable(conn, "room", "m-1")?.is_some());

    // A post whose answer never came: the next post cannot be clean, and a
    // refusal of that one proves nothing about the first.
    retried(conn, seq)?;
    begin(conn, seq)?;
    begin(conn, seq)?;
    assert_eq!(state(conn, seq)?, Some(Dispatch::Possibly));
    answered(conn, seq, true)?;
    failed(conn, seq)?;
    assert_eq!(state(conn, seq)?, Some(Dispatch::Possibly));
    assert!(revisable(conn, "room", "m-1")?.is_none());
    // Failing again, or a retry, never clears it.
    retried(conn, seq)?;
    begin(conn, seq)?;
    failed(conn, seq)?;
    assert!(revisable(conn, "room", "m-1")?.is_none());
    Ok(())
}

#[test]
fn a_lost_answer_or_an_entry_from_before_the_record_is_never_revisable() -> Result<(), StoreError> {
    let db = store()?;
    let conn = db.conn();
    let seq = queued(conn)?;
    begin(conn, seq)?;
    answered(conn, seq, false)?;
    failed(conn, seq)?;
    assert_eq!(state(conn, seq)?, Some(Dispatch::Possibly));
    assert!(revisable(conn, "room", "m-1")?.is_none());
    // An entry queued before this record existed has none.
    conn.execute("DELETE FROM text_sends WHERE seq = ?1", [seq])?;
    assert_eq!(state(conn, seq)?, None);
    assert!(revisable(conn, "room", "m-1")?.is_none());
    Ok(())
}

#[test]
fn a_replacement_names_its_version_and_queues_behind_later_work() -> Result<(), StoreError> {
    let db = store()?;
    let conn = db.conn();
    let seq = queued(conn)?;
    conn.execute("INSERT INTO outbox_without_agents (seq) VALUES (?1)", [seq])?;
    failed(conn, seq)?;
    // Work queued after the failure, such as a member's removal.
    outbox::queue_message(conn, "room", None, b"later change", 3)?;
    let later = conn.last_insert_rowid();
    let version = revisable(conn, "room", "m-1")?.ok_or(StoreError::Db)?;
    assert_eq!(version, seq as u64);
    assert_eq!(replace(conn, &replacement(version + 100))?, None);
    let new = replace(conn, &replacement(version))?.ok_or(StoreError::Db)?;
    assert!(
        new > later as u64,
        "the new words wait behind the later work"
    );
    assert!(outbox::for_message(conn, "room", "m-1")?.is_some_and(|entry| entry.seq == new as i64));
    assert!(outbox::get(conn, seq)?.is_none(), "the old entry is gone");
    let entry = outbox::get(conn, new as i64)?.ok_or(StoreError::Db)?;
    assert_eq!(entry.plaintext.as_deref(), Some(b"new bytes".as_slice()));
    assert!(entry.body.is_none() && entry.token.is_none());
    assert_eq!(state(conn, new as i64)?, Some(Dispatch::Never));
    assert!(crate::messages::requires_agent_free(conn, new as i64)?);
    let row = crate::store::messages::get(conn, "room", "m-1")?.ok_or(StoreError::Db)?;
    assert_eq!(row.message.text, "new words");
    assert_eq!(row.message.state, crate::store::messages::State::Sending);
    assert_eq!(row.rowid, 1, "the message keeps its place in the timeline");
    // An older version, or this one once sending, replaces nothing.
    assert_eq!(replace(conn, &replacement(version))?, None);
    assert_eq!(replace(conn, &replacement(new))?, None);
    Ok(())
}

#[test]
fn a_retry_replays_bytes_that_may_be_at_the_cell() -> Result<(), StoreError> {
    let db = store()?;
    let conn = db.conn();
    let seq = queued(conn)?;
    let key = outbox::sealed(conn, seq, b"token", b"sealed", 4)?;
    begin(conn, seq)?;
    answered(conn, seq, false)?;
    failed(conn, seq)?;
    retried(conn, seq)?;
    let entry = outbox::get(conn, seq)?.ok_or(StoreError::Db)?;
    assert_eq!(
        (entry.key, entry.body, entry.token, entry.epoch),
        (
            key,
            Some(b"sealed".to_vec()),
            Some(b"token".to_vec()),
            Some(4)
        )
    );
    // Provably refused bytes are sealed afresh under a new key instead.
    let refused = queued_again(conn)?;
    outbox::sealed(conn, refused, b"token", b"sealed", 4)?;
    begin(conn, refused)?;
    answered(conn, refused, true)?;
    outbox::fail(conn, refused)?;
    outbox::retry(conn, refused, 2)?;
    let entry = outbox::get(conn, refused)?.ok_or(StoreError::Db)?;
    assert!(entry.body.is_none() && entry.token.is_none() && entry.epoch.is_none());
    Ok(())
}

/// New words never keep a display choice made for the old words' card
/// (docs/guidelines/app.md F3); a refused replacement keeps it.
#[test]
fn a_replacement_clears_a_hidden_card() -> Result<(), StoreError> {
    use crate::outcome::CardKind;
    use crate::store::card_display;
    let db = store()?;
    let conn = db.conn();
    let seq = queued(conn)?;
    failed(conn, seq)?;
    card_display::set(conn, "room", "m-1", CardKind::Web, 0, true)?;
    let hidden = |conn: &Connection| {
        card_display::detail(conn, "room", "m-1", CardKind::Web)
            .map(|detail| detail.is_some_and(|detail| detail.compact))
    };
    let version = revisable(conn, "room", "m-1")?.ok_or(StoreError::Db)?;
    assert_eq!(replace(conn, &replacement(version + 100))?, None);
    assert!(hidden(conn)?);
    assert!(replace(conn, &replacement(version))?.is_some());
    assert!(!hidden(conn)?);
    Ok(())
}

/// A second tracked text, for a message of its own.
fn queued_again(conn: &Connection) -> Result<i64, StoreError> {
    conn.execute(
        "INSERT INTO messages(rowid, chat_id, id, mine, text, at, state)
         VALUES (2, 'room', 'm-2', 1, 'other', 100, 'sending')",
        [],
    )?;
    outbox::queue_message(conn, "room", Some("m-2"), b"other bytes", 1)?;
    track(conn, "room", "m-2")?;
    Ok(conn.last_insert_rowid())
}

fn replacement(version: u64) -> Replacement<'static> {
    Replacement {
        chat_id: "room",
        message_id: "m-1",
        version,
        plaintext: b"new bytes",
        text: "new words",
        text_format: Some(1),
        reply_to: None,
        now: 9,
    }
}

/// The rows an older release left, upgraded by the real migration: a text
/// queued offline (no frame) is sealed and sent as usual, a sealed text is
/// only replayed, and media keeps no record and its old behaviour.
#[test]
fn an_upgrade_classifies_only_legacy_text_entries() -> Result<(), StoreError> {
    use crate::store::schema::{MIGRATIONS, migrate};
    let mut conn = Connection::open_in_memory()?;
    let before = MIGRATIONS
        .iter()
        .position(|migration| *migration == crate::store::drafts::MIGRATION)
        .ok_or(StoreError::Db)?;
    for migration in &MIGRATIONS[..before] {
        conn.execute_batch(migration)?;
    }
    conn.pragma_update(None, "user_version", before as i64)?;
    conn.execute_batch(
        "INSERT INTO chats(id, group_id, mls_group_id, created_at, updated_at, kind)
             VALUES ('room', 'room@example.test', x'01', 1, 1, 'group');
         INSERT INTO messages(rowid, chat_id, id, mine, text, at, state) VALUES
             (1, 'room', 'offline', 1, 'queued offline', 100, 'sending'),
             (2, 'room', 'sealed', 1, 'sealed before', 100, 'sending'),
             (3, 'room', 'photo', 1, '', 100, 'sending');
         INSERT INTO attachments(chat_id, message_id, idx, media_type, name, size, key, digest,
             sealed_len, at, state) VALUES
             ('room', 'photo', 0, 'image/jpeg', 'a.jpg', 1, zeroblob(32), zeroblob(32), 2, 100,
              'cached');
         INSERT INTO outbox(key, chat_id, kind, message_id, plaintext, created_at) VALUES
             ('k1', 'room', 'message', 'offline', x'00', 1),
             ('k3', 'room', 'message', 'photo', x'00', 1);
         INSERT INTO outbox(key, chat_id, kind, message_id, plaintext, token, body, epoch,
             created_at) VALUES ('k2', 'room', 'message', 'sealed', x'00', x'01', x'02', 4, 1);",
    )?;
    migrate(&mut conn)?;
    let seq = |id: &str| -> Result<i64, StoreError> {
        outbox::for_message(&conn, "room", id)?
            .map(|entry| entry.seq)
            .ok_or(StoreError::Db)
    };
    // Frameless: never dispatched, so the flush seals and posts it.
    let offline = seq("offline")?;
    assert_eq!(state(&conn, offline)?, Some(Dispatch::Never));
    assert!(!replays(&conn, offline)?);
    // Sealed: possibly at the cell, so a retry replays the frame as it is.
    let sealed = seq("sealed")?;
    assert_eq!(state(&conn, sealed)?, Some(Dispatch::Possibly));
    outbox::fail(&conn, sealed)?;
    outbox::retry(&conn, sealed, 2)?;
    let entry = outbox::get(&conn, sealed)?.ok_or(StoreError::Db)?;
    assert_eq!((entry.key.as_str(), entry.body), ("k2", Some(vec![2])));
    conn.execute("UPDATE outbox SET failed = 1 WHERE seq = ?1", [sealed])?;
    conn.execute(
        "UPDATE messages SET state = 'failed' WHERE id = 'sealed'",
        [],
    )?;
    assert!(revisable(&conn, "room", "sealed")?.is_none());
    // Media: no record, nothing changes for it.
    let photo = seq("photo")?;
    assert_eq!(state(&conn, photo)?, None);
    assert!(!replays(&conn, photo)?);
    Ok(())
}
