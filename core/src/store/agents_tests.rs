//! Encrypted roster and origin recovery proofs (docs/guidelines/envelopes.md
//! E2; docs/guidelines/agents.md A3–A5).

#![allow(clippy::unwrap_used)]

use super::*;
use crate::store::Store;

fn joining(id: &str, key: u8) -> StoredAgent {
    StoredAgent {
        id: id.into(),
        key: [key; 32],
        label: "Agent".into(),
        card: Some(vec![1, 2]),
        envelope: Some(vec![3, 4]),
        chat_id: None,
        state: State::Joining,
        needs_renewal: false,
        expires_at: 40,
        last_seen_at: None,
        approved_on: "Phone".into(),
        tried_at: None,
        created_at: 10,
    }
}

#[test]
fn recently_tried_agent_does_not_starve_other_candidates() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("flare.db"), &[42; 32]).unwrap();
    let conn = store.conn();
    let first = joining("first", 1);
    let second = joining("second", 2);
    upsert(conn, &first).unwrap();
    upsert(conn, &second).unwrap();
    assert_eq!(
        joining_due(conn, 20).unwrap(),
        [first.clone(), second.clone()]
    );
    touch_attempt(conn, &first.id, 30).unwrap();
    assert_eq!(
        joining_due(conn, 20).unwrap(),
        std::slice::from_ref(&second)
    );
    revoke(conn, "first").unwrap();
    assert_eq!(joining_due(conn, 35).unwrap(), [second]);
}

#[test]
fn origin_reopens_with_the_exact_registration_request() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("flare.db");
    let key = [42; 32];
    let store = Store::open(&path, &key).unwrap();
    let entry = joining("pending", 1);
    upsert(store.conn(), &entry).unwrap();
    let request = ChatOrigin {
        chat_id: "chat".into(),
        creation_key: "original".into(),
        member_ref: "member".into(),
        token_hash: "hash".into(),
        packages_json: "[]".into(),
    };
    save_origin(store.conn(), &entry.id, &request).unwrap();
    drop(store);
    let store = Store::open(&path, &key).unwrap();
    let conn = store.conn();
    upsert(conn, &entry).unwrap();
    save_origin(conn, &entry.id, &request).unwrap();
    let different = ChatOrigin {
        creation_key: "replacement".into(),
        ..request.clone()
    };
    assert!(save_origin(conn, &entry.id, &different).is_err());
    assert_eq!(origin(conn, &entry.id).unwrap(), Some(request));
    clear_origin(conn, &entry.id).unwrap();
    assert!(origin(conn, &entry.id).unwrap().is_none());
}

#[test]
fn repeated_notice_cannot_relabel_rekey_or_reactivate() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("flare.db"), &[42; 32]).unwrap();
    let conn = store.conn();
    let mut replay = joining("agent", 1);
    upsert(conn, &replay).unwrap();
    seen(conn, &replay.id, 60, Some(30), false).unwrap();
    assert!(set_card(conn, &replay.id, b"new card", b"new envelope", 60).unwrap());
    replay.label = "Replacement".into();
    upsert(conn, &replay).unwrap();
    assert!(seen(conn, &replay.id, 60, Some(30), true).unwrap());
    assert!(!upsert(conn, &replay).unwrap());
    assert!(!seen(conn, &replay.id, 50, Some(20), true).unwrap());
    assert!(!seen(conn, &replay.id, 50, Some(20), false).unwrap());
    let saved = by_id(conn, &replay.id).unwrap().unwrap();
    assert_eq!(saved.state, State::Revoked);
    assert_eq!(saved.label, "Agent");
    assert_eq!(saved.expires_at, 60);
    assert_eq!(saved.last_seen_at, Some(30));
    assert_eq!(saved.card.as_deref(), Some(b"new card".as_slice()));
    assert_eq!(saved.envelope.as_deref(), Some(b"new envelope".as_slice()));
    replay.key = [2; 32];
    assert!(upsert(conn, &replay).is_err());
    assert!(by_key(conn, &replay.key).unwrap().is_none());
}

#[test]
fn renewal_does_not_replace_the_exact_material_for_a_pending_add() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("flare.db"), &[42; 32]).unwrap();
    let conn = store.conn();
    let original = joining("agent", 1);
    upsert(conn, &original).unwrap();
    set_card(conn, &original.id, b"card 2", b"credential 2", 60).unwrap();
    set_card(conn, &original.id, b"card 3", b"credential 3", 70).unwrap();
    let held = admission_material(conn, &original.id).unwrap().unwrap();
    assert_eq!(Some(held.card), original.card);
    assert_eq!(Some(held.envelope), original.envelope);
    clear_admission_material(conn, &original.id).unwrap();
    assert!(admission_material(conn, &original.id).unwrap().is_none());
}
