//! Outbox settlement and retry proofs (docs/guidelines/delivery.md D15–D17).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::store::schema::migrate;

#[test]
fn remade_counts_unseals_and_rebuilds() {
    let mut conn = Connection::open_in_memory().unwrap();
    migrate(&mut conn).unwrap();
    conn.execute(
        "INSERT INTO chats (id, mls_group_id, created_at, updated_at)
             VALUES ('chat', X'01', 0, 0)",
        [],
    )
    .unwrap();
    queue_message(&conn, "chat", Some("message"), b"plain", 1).unwrap();
    let message = conn.last_insert_rowid();
    let built = |epoch| Built {
        token: vec![epoch as u8],
        body: vec![epoch as u8],
        epoch,
    };
    queue_commit(&conn, "chat", &built(1), &CommitIntent::Update, 1).unwrap();
    let commit = conn.last_insert_rowid();
    let read = |seq| get(&conn, seq).unwrap().unwrap();
    let key = read(commit).key;
    tried(&conn, commit).unwrap();
    assert_eq!(read(commit).remade, 0);
    assert_eq!(read(commit).key, key);
    for epoch in 1..=2 {
        sealed(&conn, message, b"token", b"ciphertext", epoch).unwrap();
        unseal(&conn, message).unwrap();
    }
    unseal(&conn, commit).unwrap();
    let built = built(2);
    sealed(&conn, commit, &built.token, &built.body, built.epoch).unwrap();
    assert_eq!(read(message).remade, 2);
    let rebuilt = read(commit);
    assert_eq!(rebuilt.remade, 1);
    assert_ne!(rebuilt.key, key);
    assert_eq!(rebuilt.intent, Some(CommitIntent::Update));
    assert_eq!(rebuilt.body.as_deref(), Some([2].as_slice()));
    fail(&conn, message).unwrap();
    retry(&conn, message, 2).unwrap();
    assert_eq!(read(message).remade, 0);
}

#[test]
fn a_restart_after_a_backward_clock_step_does_not_extend_the_wait() {
    let mut conn = Connection::open_in_memory().unwrap();
    migrate(&mut conn).unwrap();
    conn.execute(
        "INSERT INTO chats (id, mls_group_id, created_at, updated_at)
             VALUES ('chat', X'01', 0, 0)",
        [],
    )
    .unwrap();
    queue_message(&conn, "chat", Some("message"), b"plain", 100).unwrap();
    let seq = conn.last_insert_rowid();
    wait(&conn, seq, 100, 3).unwrap();
    restore_waits(&conn, 104).unwrap();
    assert_eq!(next_wait(&conn).unwrap(), Some(103));
    restore_waits(&conn, 90).unwrap();
    assert_eq!(next_wait(&conn).unwrap(), Some(93));
}

#[test]
fn erasing_a_parent_cancels_pins_the_cell_cannot_have_and_keeps_exposed_bytes() {
    let mut conn = Connection::open_in_memory().unwrap();
    migrate(&mut conn).unwrap();
    conn.execute(
        "INSERT INTO chats (id, mls_group_id, created_at, updated_at)
             VALUES ('chat', X'01', 0, 0)",
        [],
    )
    .unwrap();
    let pin = |target: &str| {
        format!(r#"{{"v":1,"id":"p","sent_at":1,"kind":"pin","target":"{target}","pinned":true}}"#)
    };
    let mut seqs = Vec::new();
    for target in ["parent", "parent", "parent", "other"] {
        queue_message(&conn, "chat", None, pin(target).as_bytes(), 1).unwrap();
        let seq = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO pin_sends (seq, chat_id, message_id, pinned, at, event)
             VALUES (?1, 'chat', ?2, 1, 1, 'p')",
            params![seq, target],
        )
        .unwrap();
        seqs.push(seq);
    }
    // Sealed and refused for sure (a 429), then sealed with no answer.
    sealed(&conn, seqs[1], b"token", b"refused", 3).unwrap();
    sealed(&conn, seqs[2], b"token", b"in flight", 3).unwrap();
    crate::store::references::expose(&conn, seqs[2], true).unwrap();
    for erase_reactions in [false, true] {
        cancel_targeted_actions(&conn, "chat", "parent", erase_reactions).unwrap();
    }
    assert!(get(&conn, seqs[0]).unwrap().is_none());
    assert!(get(&conn, seqs[1]).unwrap().is_none());
    let flying = get(&conn, seqs[2]).unwrap().unwrap();
    assert_eq!(flying.body.as_deref(), Some(b"in flight".as_slice()));
    assert!(get(&conn, seqs[3]).unwrap().is_some());
    // A definite refusal of those bytes makes the next sealing a first one.
    unseal(&conn, seqs[2]).unwrap();
    assert!(!crate::store::references::exposed(&conn, seqs[2]).unwrap());
}
