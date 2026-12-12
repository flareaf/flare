//! Reference order, convergence and erasure in SQLite (ARCHITECTURE.md D10;
//! docs/guidelines/envelopes.md E2).

use super::*;
use crate::store::{
    edits, forgotten,
    history::rows::tests::{OTHER_GROUP, chat, live, store},
    messages::State,
};

const ANA: [u8; 32] = [1; 32];
const BEN: [u8; 32] = [2; 32];

fn action(pinned: bool, at: u64, actor: [u8; 32], event: &str) -> Pin {
    Pin {
        pinned,
        at,
        actor,
        event: event.into(),
    }
}

fn shelf(conn: &Connection, chat: Option<&str>) -> Result<Vec<String>, StoreError> {
    let (rows, _) = page(conn, List::Pinned, chat, None, 0, &ANA, 10, |_| Ok(true))?;
    Ok(rows.into_iter().map(|row| row.message_id).collect())
}

#[test]
fn every_arrival_order_and_repeat_converges_on_the_newest_action() -> Result<(), StoreError> {
    let actions = [
        action(true, 10, ANA, "a"),
        action(false, 12, BEN, "b"),
        // Same stamp: the larger actor wins, then the larger event id.
        action(true, 12, ANA, "z"),
        action(true, 11, BEN, "c"),
    ];
    let orders: [[usize; 4]; 4] = [[0, 1, 2, 3], [3, 2, 1, 0], [1, 3, 0, 2], [2, 0, 3, 1]];
    for order in orders {
        let conn = store()?;
        let id = live(&conn, "local", 1, 1, State::Received)?.message.id;
        for index in order {
            apply_pin(&conn, "local", &id, &actions[index])?;
            // A redelivered action never moves the state again.
            assert!(!apply_pin(&conn, "local", &id, &actions[index])?);
        }
        assert_eq!(pin(&conn, "local", &id)?, Some(action(false, 12, BEN, "b")));
        assert!(shelf(&conn, None)?.is_empty(), "{order:?}");
    }
    Ok(())
}

#[test]
fn an_unpin_tombstone_outlives_a_late_older_pin_and_only_visible_changes_count()
-> Result<(), StoreError> {
    let conn = store()?;
    let id = live(&conn, "local", 1, 1, State::Received)?.message.id;
    assert!(apply_pin(&conn, "local", &id, &action(true, 5, ANA, "a"))?);
    // A newer pin of an already pinned message moves its attribution and order.
    assert!(apply_pin(&conn, "local", &id, &action(true, 6, BEN, "b"))?);
    assert!(apply_pin(&conn, "local", &id, &action(false, 7, ANA, "c"))?);
    assert!(!apply_pin(&conn, "local", &id, &action(true, 6, BEN, "d"))?);
    assert!(shelf(&conn, Some("local"))?.is_empty());
    // A message this device never had cannot gain a reference.
    assert!(!apply_pin(
        &conn,
        "local",
        "missing",
        &action(true, 9, ANA, "e")
    )?);
    assert_eq!(pin(&conn, "local", "missing")?, None);
    Ok(())
}

#[test]
fn forgetting_retraction_and_expiry_win_over_saves_and_pins() -> Result<(), StoreError> {
    let conn = store()?;
    let forgotten_id = live(&conn, "local", 1, 1, State::Received)?.message.id;
    let retracted = live(&conn, "local", 2, 1, State::Received)?.message.id;
    let due = live(&conn, "local", 3, 1, State::Received)?.message.id;
    conn.execute(
        "UPDATE messages SET expires_at = 50 WHERE chat_id = 'local' AND id = ?1",
        [&due],
    )?;
    for id in [&forgotten_id, &retracted, &due] {
        save(&conn, "local", id, 1)?;
        apply_pin(&conn, "local", id, &action(true, 1, ANA, id))?;
    }
    forgotten::forget(&conn, "local", std::slice::from_ref(&forgotten_id), 2)?;
    assert!(edits::retract(&conn, "local", &retracted)?);
    assert_eq!(pin(&conn, "local", &forgotten_id)?, None);
    assert_eq!(pin(&conn, "local", &retracted)?, None);
    let (saved, _) = page(&conn, List::Saved, None, None, 60, &ANA, 10, |_| Ok(true))?;
    assert!(saved.is_empty(), "a due message is listed before its sweep");
    let (pinned, _) = page(&conn, List::Pinned, None, None, 60, &ANA, 10, |_| Ok(true))?;
    assert!(pinned.is_empty());
    // Before its deadline it is still there.
    assert_eq!(shelf(&conn, None)?, vec![due]);
    Ok(())
}

#[test]
fn pages_run_newest_first_by_keyset_and_skip_chats_the_caller_refuses() -> Result<(), StoreError> {
    let conn = store()?;
    chat(&conn, "other", Some(OTHER_GROUP), "group", "active")?;
    let mut ids = Vec::new();
    for n in 1..=3 {
        let id = live(&conn, "local", n, 1, State::Received)?.message.id;
        save(&conn, "local", &id, u64::from(n))?;
        ids.push(id);
    }
    let other = live(&conn, "other", 9, 1, State::Received)?.message.id;
    save(&conn, "other", &other, 10)?;
    // Saving twice keeps the first time.
    save(&conn, "local", &ids[0], 99)?;

    let (first, more) = page(&conn, List::Saved, None, None, 0, &ANA, 2, |_| Ok(true))?;
    assert!(more);
    assert_eq!(first[0].message_id, other);
    assert_eq!(first[1].message_id, ids[2]);
    let last = first.last().map(|row| After {
        at: row.at,
        chat_id: row.chat_id.clone(),
        message_id: row.message_id.clone(),
    });
    let (rest, more) = page(&conn, List::Saved, None, last.as_ref(), 0, &ANA, 2, |_| {
        Ok(true)
    })?;
    assert!(!more);
    let rest: Vec<_> = rest.into_iter().map(|row| row.message_id).collect();
    assert_eq!(rest, vec![ids[1].clone(), ids[0].clone()]);

    let (scoped, _) = page(&conn, List::Saved, Some("other"), None, 0, &ANA, 10, |_| {
        Ok(true)
    })?;
    assert_eq!(scoped.len(), 1);
    let (allowed, more) = page(&conn, List::Saved, None, None, 0, &ANA, 3, |chat| {
        Ok(chat == "local")
    })?;
    assert!(!more && allowed.iter().all(|row| row.chat_id == "local"));
    assert_eq!(allowed.len(), 3);
    unsave(&conn, "other", &other)?;
    let (left, _) = page(&conn, List::Saved, Some("other"), None, 0, &ANA, 10, |_| {
        Ok(true)
    })?;
    assert!(left.is_empty());
    Ok(())
}

#[test]
fn an_own_send_shows_over_the_accepted_pin_until_the_cell_answers() -> Result<(), StoreError> {
    let conn = store()?;
    let id = live(&conn, "local", 1, 1, State::Received)?.message.id;
    apply_pin(&conn, "local", &id, &action(true, 5, BEN, "b"))?;
    let send = |at: u64, event: &str| -> Result<i64, StoreError> {
        crate::store::outbox::queue_message(&conn, "local", None, b"{}", 0)?;
        let seq = conn.last_insert_rowid();
        queue_send(&conn, seq, "local", &id, &action(false, at, ANA, event))?;
        Ok(seq)
    };

    // A refused unpin leaves the accepted pin shown.
    let refused = send(6, "u")?;
    assert_eq!(
        shown(&conn, "local", &id, &ANA)?.map(|pin| pin.pinned),
        Some(false)
    );
    assert!(shelf(&conn, None)?.is_empty());
    assert_eq!(pinned_in(&conn, "local", &ANA)?.len(), 0);
    assert_eq!(
        settle_send(&conn, refused, &ANA, false)?.as_deref(),
        Some("local")
    );
    assert_eq!(shelf(&conn, None)?, vec![id.clone()]);
    assert_eq!(pin(&conn, "local", &id)?, Some(action(true, 5, BEN, "b")));

    // A failed entry stops showing even before it is settled.
    let failed = send(7, "f")?;
    crate::store::outbox::fail(&conn, failed)?;
    assert!(pinned_in(&conn, "local", &ANA)?.contains(&id));

    // An accepted one becomes the accepted state, ordered by its own stamp.
    let accepted = send(8, "a")?;
    assert!(!exposed(&conn, accepted)?);
    expose(&conn, accepted, true)?;
    assert!(exposed(&conn, accepted)?);
    settle_send(&conn, accepted, &ANA, true)?;
    assert_eq!(pin(&conn, "local", &id)?, Some(action(false, 8, ANA, "a")));
    assert_eq!(settle_send(&conn, accepted, &ANA, true)?, None);
    Ok(())
}

#[test]
fn only_the_echo_of_the_exact_bytes_settles_a_queued_or_watched_send() -> Result<(), StoreError> {
    let conn = store()?;
    let id = live(&conn, "local", 1, 1, State::Received)?.message.id;
    let send = |event: &str, sealed: &[u8]| -> Result<i64, StoreError> {
        crate::store::outbox::queue_message(&conn, "local", None, b"{}", 0)?;
        let seq = conn.last_insert_rowid();
        queue_send(&conn, seq, "local", &id, &action(true, 5, ANA, event))?;
        crate::store::outbox::sealed(&conn, seq, b"token", sealed, 1)?;
        Ok(seq)
    };

    let queued = send("q", b"queued bytes")?;
    assert!(!echoed(&conn, "local", b"other bytes", &ANA)?);
    assert!(!echoed(&conn, "other", b"queued bytes", &ANA)?);
    assert!(echoed(&conn, "local", b"queued bytes", &ANA)?);
    assert!(crate::store::outbox::get(&conn, queued)?.is_none());
    assert_eq!(pin(&conn, "local", &id)?, Some(action(true, 5, ANA, "q")));

    // Given up on after an ambiguous attempt: no longer shown, but its
    // echo still makes it accepted, once.
    let watched = send("w", b"watched bytes")?;
    watch(&conn, watched, b"watched bytes")?;
    settle_send(&conn, watched, &ANA, false)?;
    crate::store::outbox::remove(&conn, watched)?;
    apply_pin(&conn, "local", &id, &action(false, 6, BEN, "u"))?;
    assert!(shelf(&conn, None)?.is_empty());
    assert!(echoed(&conn, "local", b"watched bytes", &ANA)?);
    assert!(!echoed(&conn, "local", b"watched bytes", &ANA)?);
    // Ordered by its own stamp: the later unpin still wins.
    assert_eq!(pin(&conn, "local", &id)?, Some(action(false, 6, BEN, "u")));
    Ok(())
}
