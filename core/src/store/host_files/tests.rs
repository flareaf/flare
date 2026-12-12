//! SQLCipher draft approval and resume invariants, with the ciphertext in a
//! staged file (docs/guidelines/envelopes.md E2; delivery.md D11–D12).

use super::*;
use crate::blob::crypto::seal_bytes;

fn database() -> Result<Connection, StoreError> {
    let conn = Connection::open_in_memory()?;
    conn.execute_batch("CREATE TABLE chats(id TEXT PRIMARY KEY); INSERT INTO chats VALUES ('c');")?;
    conn.execute_batch(MIGRATION)?;
    conn.execute_batch(REBUILD_MIGRATION)?;
    conn.execute_batch(REPLY_MIGRATION)?;
    conn.execute_batch(REVIEW_POST_MIGRATION)?;
    Ok(conn)
}

fn scope() -> Scope {
    Scope {
        chat_id: "c".into(),
        room: b"mls room".to_vec(),
        group_id: "routed-group".into(),
        agent_key: [9; 32],
        floor: 7,
    }
}

fn draft<'a>(phase: Phase, sealed: &'a Sealed) -> Draft<'a> {
    Draft {
        phase,
        preview: "preview",
        sealed,
        text_format: Some(1),
        document: Some(r#"{"long_form":true}"#),
        reply_to: Some("answered"),
    }
}

fn reservation(name: &str) -> Reserved {
    Reserved {
        upload_id: format!("{name} upload"),
        blob_id: format!("{name} blob"),
    }
}

#[test]
fn approval_keeps_the_sealed_file_and_exact_reservation_across_retry() -> Result<(), StoreError> {
    let conn = database()?;
    let (sealed, _) = seal_bytes(b"a file").map_err(|_| StoreError::Db)?;
    let scope = scope();
    let review = reservation("review");
    let target = reservation("target");
    insert(&conn, "held", &scope, &draft(Phase::Review, &sealed))?;
    let pending = due(&conn, 1)?.ok_or(StoreError::Db)?;
    assert_eq!((pending.phase, pending.ready), (Phase::Review, false));
    assert_eq!(pending.total, sealed.sealed_len);
    // No conversation upload before approval; the review copy's only once.
    assert!(!reserved(&conn, "held", Phase::Target, &target)?);
    assert!(reserved(&conn, "held", Phase::Review, &review)?);
    assert!(!reserved(&conn, "held", Phase::Review, &target)?);
    let resumed = due(&conn, 1)?.ok_or(StoreError::Db)?.reservation;
    assert_eq!(
        resumed.map(|kept| kept.blob_id),
        Some(review.blob_id.clone())
    );
    // An approval cannot release a draft its sponsor has not been shown.
    release(&conn, "held")?;
    assert_eq!(phase(&conn, "held")?, Some(Phase::Review));
    assert!(!reviewed(&conn, "held", "another blob", 41)?);
    assert!(reviewed(&conn, "held", &review.blob_id, 41)?);
    // Announced once its review copy, outbox entry 41, has settled; live
    // once the announcement, entry 42, has.
    assert_eq!(review_posted(&conn, 40)?, None);
    assert_eq!(review_posted(&conn, 41)?, Some(("held".to_owned(), true)));
    assert_eq!(review_posted(&conn, 41)?, None);
    announced(&conn, "held", 42)?;
    assert_eq!(review_posted(&conn, 42)?, Some(("held".to_owned(), false)));
    assert_eq!(review_posted(&conn, 42)?, None);
    // The finished review upload is not cancelled with the draft.
    assert!(cancel_due(&conn, 1)?.is_none());

    let shown = due(&conn, 1)?.ok_or(StoreError::Db)?;
    release(&conn, "held")?;
    // A check of the old pending snapshot cannot defer the newly approved transfer.
    defer(&conn, &shown, 40, 40)?;
    let approved = due(&conn, 1)?.ok_or(StoreError::Db)?;
    assert_eq!((approved.phase, approved.ready), (Phase::Target, true));
    assert_eq!(approved.scope.floor, 7);
    assert!(approved.reservation.is_none());
    assert!(reserved(&conn, "held", Phase::Target, &target)?);
    assert!(!reserved(
        &conn,
        "held",
        Phase::Target,
        &reservation("second")
    )?);
    defer(&conn, &approved, 10, 300)?;
    insert(&conn, "next", &scope, &draft(Phase::Target, &sealed))?;
    assert_eq!(due(&conn, 2)?.ok_or(StoreError::Db)?.id, "next");
    assert_eq!(count(&conn)?, 2);
    discard(&conn, "next")?;
    assert!(due(&conn, 9)?.is_none());
    let retry = due(&conn, 10)?.ok_or(StoreError::Db)?;
    assert_eq!(retry.not_before, 300);
    let kept = retry.reservation.ok_or(StoreError::Db)?;
    assert_eq!(
        (&kept.upload_id, &kept.blob_id),
        (&target.upload_id, &target.blob_id)
    );
    let stored = payload(&conn, "held")?.ok_or(StoreError::Db)?;
    assert_eq!(stored.sealed.key, sealed.key);
    assert_eq!(stored.sealed.digest, sealed.digest);
    assert_eq!(stored.sealed.sealed_len, sealed.sealed_len);
    assert_eq!(stored.text_format, Some(1));
    assert_eq!(stored.document.as_deref(), Some(r#"{"long_form":true}"#));
    assert_eq!(stored.reply_to.as_deref(), Some("answered"));
    assert_eq!(ids(&conn)?, ["held"]);
    discard(&conn, "held")?;
    assert!(payload(&conn, "held")?.is_none());
    assert!(due(&conn, 300)?.is_none());
    let (abandoned, expires_at) = cancel_due(&conn, 300)?.ok_or(StoreError::Db)?;
    assert_eq!(abandoned, target.upload_id);
    assert!(expires_at > 300);
    settle_cancel(&conn, &abandoned, Some(301))?;
    assert!(cancel_due(&conn, 300)?.is_none());
    assert_eq!(cancel_due(&conn, 301)?.ok_or(StoreError::Db)?.0, abandoned);
    settle_cancel(&conn, &abandoned, None)?;

    // A draft dropped mid-review cancels the review upload.
    insert(&conn, "dropped", &scope, &draft(Phase::Review, &sealed))?;
    assert!(reserved(&conn, "dropped", Phase::Review, &review)?);
    revoke(&conn)?;
    assert_eq!(
        cancel_due(&conn, 302)?.ok_or(StoreError::Db)?.0,
        review.upload_id
    );
    settle_cancel(&conn, &review.upload_id, None)?;

    insert(&conn, "sent", &scope, &draft(Phase::Target, &sealed))?;
    assert!(reserved(&conn, "sent", Phase::Target, &target)?);
    completed(&conn, "sent")?;
    assert!(cancel_due(&conn, 302)?.is_none());
    Ok(())
}

#[test]
fn a_draft_may_be_as_large_as_a_cell_stores_and_no_larger() -> Result<(), StoreError> {
    let conn = database()?;
    let (sealed, _) = seal_bytes(b"x").map_err(|_| StoreError::Db)?;
    let scope = scope();
    let mut at_limit = draft(Phase::Target, &sealed);
    let largest = Sealed {
        key: sealed.key,
        digest: sealed.digest,
        plain_len: 104_857_600,
        sealed_len: sealed.sealed_len,
    };
    at_limit.sealed = &largest;
    insert(&conn, "largest", &scope, &at_limit)?;
    let over = Sealed {
        key: sealed.key,
        digest: sealed.digest,
        plain_len: 104_857_601,
        sealed_len: sealed.sealed_len,
    };
    at_limit.sealed = &over;
    assert!(insert(&conn, "over", &scope, &at_limit).is_err());
    assert_eq!(ids(&conn)?, ["largest"]);
    Ok(())
}

#[test]
fn inline_legacy_drafts_move_to_staged_files_once() -> Result<(), StoreError> {
    let conn = Connection::open_in_memory()?;
    conn.execute_batch("CREATE TABLE chats(id TEXT PRIMARY KEY); INSERT INTO chats VALUES ('c');")?;
    conn.execute_batch(MIGRATION)?;
    let (sealed, bytes) =
        seal_bytes(b"an older release kept me inline").map_err(|_| StoreError::Db)?;
    // Rows exactly as the older release wrote them: one held, one approved.
    for (id, ready) in [("held", false), ("sent", true)] {
        conn.execute(
            "INSERT INTO host_files (send_id, chat_id, room, group_id, agent_key, floor,
                                     ready, preview, plain_len, key, digest, sealed)
             VALUES (?1, 'c', x'00', 'g', ?2, 0, ?3, 'preview', ?4, ?5, ?6, ?7)",
            params![
                id,
                [9u8; 32],
                ready,
                sealed.plain_len as i64,
                sealed.key,
                sealed.digest,
                bytes
            ],
        )?;
    }
    conn.execute_batch(REBUILD_MIGRATION)?;
    conn.execute_batch(REPLY_MIGRATION)?;
    assert_eq!(phase(&conn, "held")?, Some(Phase::Held));
    assert_eq!(phase(&conn, "sent")?, Some(Phase::Target));
    // Still inline: nothing to send from, and no turn, until it is moved.
    assert!(payload(&conn, "held")?.is_none());
    assert!(due(&conn, u64::MAX >> 1)?.is_none());

    let dir = tempfile::tempdir().map_err(|_| StoreError::Db)?;
    upgrade_inline(&conn, dir.path())?;
    assert_eq!(due(&conn, 0)?.ok_or(StoreError::Db)?.id, "held");
    for id in ["held", "sent"] {
        let path = staged(dir.path(), id).ok_or(StoreError::Db)?;
        assert_eq!(std::fs::read(&path).ok(), Some(bytes.clone()));
        let moved = payload(&conn, id)?.ok_or(StoreError::Db)?;
        assert_eq!(moved.sealed.key, sealed.key);
        assert_eq!(moved.sealed.sealed_len, bytes.len() as u64);
    }
    let inline: i64 = conn.query_row(
        "SELECT count(*) FROM host_files WHERE sealed IS NOT NULL",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(inline, 0);
    // Once moved, a second run touches nothing.
    std::fs::remove_file(staged(dir.path(), "held").ok_or(StoreError::Db)?)
        .map_err(|_| StoreError::Db)?;
    upgrade_inline(&conn, dir.path())?;
    assert!(!dir.path().join("held.sealed").exists());
    // An approved row upgraded from inline sends as before.
    assert!(reserved(
        &conn,
        "sent",
        Phase::Target,
        &reservation("legacy")
    )?);
    assert!(staged(dir.path(), "../escape").is_none());
    Ok(())
}

#[test]
fn a_legacy_row_that_cannot_move_stays_inline_and_the_rest_move() -> Result<(), StoreError> {
    let conn = Connection::open_in_memory()?;
    conn.execute_batch("CREATE TABLE chats(id TEXT PRIMARY KEY); INSERT INTO chats VALUES ('c');")?;
    conn.execute_batch(MIGRATION)?;
    let (sealed, bytes) = seal_bytes(b"one of many").map_err(|_| StoreError::Db)?;
    // An id core could not have made is never a path; the rows after it
    // still move, one at a time.
    for id in ["first", "../stuck", "last"] {
        conn.execute(
            "INSERT INTO host_files (send_id, chat_id, room, group_id, agent_key, floor,
                                     ready, preview, plain_len, key, digest, sealed)
             VALUES (?1, 'c', x'00', 'g', ?2, 0, 1, 'preview', ?3, ?4, ?5, ?6)",
            params![
                id,
                [9u8; 32],
                sealed.plain_len as i64,
                sealed.key,
                sealed.digest,
                bytes
            ],
        )?;
    }
    conn.execute_batch(REBUILD_MIGRATION)?;
    conn.execute_batch(REPLY_MIGRATION)?;
    let dir = tempfile::tempdir().map_err(|_| StoreError::Db)?;
    upgrade_inline(&conn, dir.path())?;
    let inline: Vec<String> = conn
        .prepare("SELECT send_id FROM host_files WHERE sealed IS NOT NULL")?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    assert_eq!(inline, ["../stuck"]);
    for id in ["first", "last"] {
        assert!(payload(&conn, id)?.is_some());
    }
    // The one left inline is never offered for upload.
    let mut offered = Vec::new();
    while let Some(work) = due(&conn, 1)? {
        offered.push(work.id.clone());
        defer(&conn, &work, 2, 0)?;
    }
    offered.sort();
    assert_eq!(offered, ["first", "last"]);
    Ok(())
}
