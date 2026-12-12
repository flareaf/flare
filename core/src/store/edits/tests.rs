//! Edit ordering, tombstone erasure and target eligibility (ARCHITECTURE.md
//! D10; docs/guidelines/envelopes.md E2).

use super::*;
use crate::content::{Body, Envelope};
use crate::store::{
    asks,
    history::rows::tests::{OTHER_GROUP, chat, live, store},
    messages::{State, System},
    outbox, reactions,
};

#[test]
fn reordered_edits_keep_the_newest_timestamp() -> Result<(), StoreError> {
    let conn = store()?;
    let id = live(&conn, "local", 1, 1, State::Received)?.message.id;

    assert!(apply(&conn, "local", &id, "newer", None, 3, "a")?);
    assert!(!apply(&conn, "local", &id, "older", None, 2, "z")?);

    let target = text_target(&conn, "local", &id)?.ok_or(StoreError::Db)?;
    assert_eq!(target.message.text, "newer");
    assert_eq!(target.message.edited_at, Some(3));
    Ok(())
}

#[test]
fn tied_edits_converge_by_event_id_in_either_delivery_order() -> Result<(), StoreError> {
    for events in [["a", "b"], ["b", "a"]] {
        let conn = store()?;
        let id = live(&conn, "local", 1, 1, State::Sent)?.message.id;
        assert!(apply(&conn, "local", &id, events[0], None, 2, events[0])?);
        assert_eq!(
            apply(&conn, "local", &id, events[1], None, 2, events[1])?,
            events[1] == "b"
        );
        assert!(!apply(&conn, "local", &id, "replay", None, 2, "b")?);

        let target = text_target(&conn, "local", &id)?.ok_or(StoreError::Db)?;
        assert_eq!(target.message.text, "b");
        assert_eq!(target.message.edit_event.as_deref(), Some("b"));
    }
    Ok(())
}

/// T5: an edit read from history first is replaced by the live copy of
/// that exact edit, marker and all; no older edit and no second portable
/// copy ever wins over either.
#[test]
fn the_live_copy_of_an_edit_replaces_its_portable_copy() -> Result<(), StoreError> {
    let conn = store()?;
    let id = live(&conn, "local", 1, 1, State::Received)?.message.id;
    assert!(apply_portable(&conn, "local", &id, "**plan**", 3, "e")?);
    assert!(!apply(&conn, "local", &id, "older", Some(1), 2, "z")?);
    assert!(!apply(&conn, "local", &id, "older", Some(1), 3, "a")?);
    assert!(apply(&conn, "local", &id, "**plan** ", Some(1), 3, "e")?);
    assert!(!apply(&conn, "local", &id, "again", Some(1), 3, "e")?);
    assert!(!apply_portable(&conn, "local", &id, "plain", 3, "e")?);
    let target = text_target(&conn, "local", &id)?.ok_or(StoreError::Db)?;
    assert_eq!(target.message.text, "**plan** ");
    assert_eq!(target.text_format, Some(1));

    // The other order: the live edit first, then its portable copy.
    let other = live(&conn, "local", 2, 1, State::Received)?.message.id;
    assert!(apply(&conn, "local", &other, "**v1**", Some(1), 3, "e")?);
    assert!(!apply_portable(&conn, "local", &other, "plain", 3, "e")?);
    let target = text_target(&conn, "local", &other)?.ok_or(StoreError::Db)?;
    assert_eq!(target.message.text, "**v1**");
    assert_eq!(target.text_format, Some(1));
    Ok(())
}

/// T5: the live and portable copies of one edit are matched by its id, not
/// its stamp: the MLS receipt clamps the sender's clock while history keeps
/// the exporter's. In either order the live copy's source and marker win,
/// the edit keeps the time first stored for it, as the change event shows
/// it, and a different edit still keeps the time order.
#[test]
fn one_edit_is_matched_by_id_across_clock_skew() -> Result<(), StoreError> {
    let conn = store()?;
    for (n, portable_at, live_at) in [(1, 9, 4), (2, 4, 9)] {
        // Portable first, then live.
        let id = live(&conn, "local", n, 1, State::Received)?.message.id;
        assert!(apply_portable(
            &conn,
            "local",
            &id,
            "plain",
            portable_at,
            "e"
        )?);
        assert!(apply(&conn, "local", &id, "**v1**", Some(1), live_at, "e")?);
        let target = text_target(&conn, "local", &id)?.ok_or(StoreError::Db)?;
        assert_eq!(
            (
                target.message.text.as_str(),
                target.text_format,
                target.message.edited_at
            ),
            ("**v1**", Some(1), Some(portable_at))
        );
        // Live first, then portable.
        let other = live(&conn, "local", n + 10, 1, State::Received)?.message.id;
        assert!(apply(
            &conn,
            "local",
            &other,
            "**v1**",
            Some(1),
            live_at,
            "e"
        )?);
        assert!(!apply_portable(
            &conn,
            "local",
            &other,
            "plain",
            portable_at,
            "e"
        )?);
        let target = text_target(&conn, "local", &other)?.ok_or(StoreError::Db)?;
        assert_eq!(
            (
                target.message.text.as_str(),
                target.text_format,
                target.message.edited_at
            ),
            ("**v1**", Some(1), Some(live_at))
        );
        // A different, older edit never wins over either.
        assert!(!apply(&conn, "local", &other, "old", None, 1, "z")?);
        assert!(!apply_portable(&conn, "local", &id, "old", 1, "z")?);
    }
    Ok(())
}

/// T5: a release that knows no marker rewrites the source without one; the
/// marker the earlier revision brought is not read with the new words.
#[test]
fn a_marker_never_outlives_the_revision_that_brought_it() -> Result<(), StoreError> {
    let conn = store()?;
    let original = live(&conn, "local", 1, 1, State::Received)?.message;
    let marked = messages::insert_text(
        &conn,
        "local",
        messages::Message {
            id: "marked".into(),
            ..original.clone()
        },
        Some(1),
    )?
    .ok_or(StoreError::Db)?;
    assert_eq!(marked.text_format, Some(1));
    assert!(apply(
        &conn,
        "local",
        &original.id,
        "**v1**",
        Some(1),
        3,
        "a"
    )?);
    for id in ["marked", original.id.as_str()] {
        assert_eq!(
            text_target(&conn, "local", id)?
                .ok_or(StoreError::Db)?
                .text_format,
            Some(1)
        );
        // What an older release's edit writes: words and stamp, no marker.
        conn.execute(
            "UPDATE messages SET text = 'legacy', edited_at = 9, edit_event = 'old'
             WHERE chat_id = 'local' AND id = ?1",
            [id],
        )?;
        let target = text_target(&conn, "local", id)?.ok_or(StoreError::Db)?;
        assert_eq!(target.message.text, "legacy");
        assert_eq!(target.text_format, None);
    }
    Ok(())
}

#[test]
fn retraction_erases_edits_and_reactions_without_touching_other_sends() -> Result<(), StoreError> {
    let mut conn = store()?;
    chat(&conn, "other", Some(OTHER_GROUP), "group", "active")?;
    let other = live(&conn, "local", 2, 1, State::Sent)?.message.id;
    let original = live(&conn, "local", 1, 1, State::Sent)?;
    let id = &original.message.id;
    live(&conn, "other", 1, 1, State::Sent)?;
    let reactor = [4; 32];
    assert!(reactions::set(
        &conn,
        "local",
        id,
        &reactor,
        Some("👍"),
        2,
        "reaction"
    )?);
    assert!(apply(&conn, "local", id, "edited words", None, 3, "edit")?);
    let queued = queue(&conn, "local", edit(id))?;
    let sealed = queue(&conn, "local", edit(id))?;
    outbox::sealed(&conn, sealed, b"token", b"ciphertext", 1)?;
    let failed = queue(&conn, "local", edit(id))?;
    outbox::fail(&conn, failed)?;
    let keep = [
        queue(&conn, "local", edit(&other))?,
        queue(&conn, "other", edit(id))?,
        queue(
            &conn,
            "local",
            Body::Reaction {
                target: id.clone(),
                emoji: "👍".into(),
                remove: false,
            },
        )?,
        queue(
            &conn,
            "local",
            Body::Retract {
                targets: vec![id.clone()],
            },
        )?,
    ];

    let tx = conn.transaction()?;
    assert!(retract(&tx, "local", id)?);
    assert!(!retract(&tx, "local", id)?);
    assert!(!apply(
        &tx,
        "local",
        id,
        "cannot come back",
        None,
        4,
        "later"
    )?);
    tx.commit()?;

    let tombstone = text_target(&conn, "local", id)?.ok_or(StoreError::Db)?;
    assert_eq!(tombstone.rowid, original.rowid);
    assert!(tombstone.message.retracted);
    assert!(tombstone.message.text.is_empty());
    assert_eq!(tombstone.message.edited_at, None);
    assert_eq!(tombstone.message.edit_event, None);
    assert_eq!(reactions::last_at(&conn, "local", id, &reactor)?, None);
    assert!(!reactions::set(
        &conn,
        "local",
        id,
        &reactor,
        Some("👍"),
        5,
        "late reaction"
    )?);
    let last = crate::store::chats::by_id(&conn, "local")?
        .and_then(|chat| chat.last)
        .ok_or(StoreError::Db)?;
    assert!(last.retracted && last.text.is_empty());
    for seq in [queued, sealed, failed] {
        assert_eq!(outbox::host_send_failed(&conn, seq)?, None);
    }
    for seq in keep {
        assert!(outbox::get(&conn, seq)?.is_some());
    }
    Ok(())
}

#[test]
fn systems_sidecars_and_unsent_rows_are_not_text_targets() -> Result<(), StoreError> {
    let conn = store()?;
    let system = messages::system_line(&conn, "local", System::Rejoined, 1)?;
    let ask = live(&conn, "local", 1, 1, State::Sent)?;
    asks::insert(
        &conn,
        "local",
        &ask.message,
        &[2; 32],
        false,
        &["Yes".into(), "No".into()],
    )?;
    let caption = live(&conn, "local", 2, 1, State::Received)?;
    conn.execute(
        "INSERT INTO attachments (chat_id, message_id, idx, media_type, size,
                                 key, digest, sealed_len, state, at)
         VALUES ('local', ?1, 0, 'image/png', 1, zeroblob(32), zeroblob(32), 1, 'remote', 1)",
        [&caption.message.id],
    )?;
    let sending = live(&conn, "local", 3, 1, State::Sending)?;
    let failed = live(&conn, "local", 4, 1, State::Failed)?;
    for row in [system, ask, caption, sending, failed] {
        let id = &row.message.id;
        assert!(text_target(&conn, "local", id)?.is_none());
        assert!(!apply(
            &conn,
            "local",
            id,
            "not a text edit",
            None,
            2,
            "edit"
        )?);
        assert!(!retract(&conn, "local", id)?);
        let unchanged = messages::get(&conn, "local", id)?.ok_or(StoreError::Db)?;
        assert_eq!(unchanged.message.text, row.message.text);
        assert!(!unchanged.message.retracted);
    }
    Ok(())
}

fn edit(target: &str) -> Body {
    Body::Edit {
        target: target.into(),
        body: "queued edit".into(),
    }
}

fn queue(conn: &Connection, chat_id: &str, body: Body) -> Result<i64, StoreError> {
    let bytes = Envelope::new("event".into(), 3, body)
        .to_bytes()
        .map_err(|_| StoreError::Db)?;
    outbox::queue_message(conn, chat_id, None, &bytes, 3)?;
    Ok(conn.last_insert_rowid())
}
