//! Contact evidence races and negative results on the real contact table (K6).

use super::*;
use crate::content::{ContactHandleFrame, ContactHandleProof, ContactHandleStatus};
use crate::outcome::{ChatKind, ContactDetails, Verification};
use crate::store::{Store, chats, contacts};

const BEN: [u8; 32] = [2; 32];
const CAL: [u8; 32] = [3; 32];
const DAY: u64 = 24 * 60 * 60;

fn binding(index: u64) -> Binding {
    Binding {
        slot: [7; 32],
        index,
    }
}

fn contact(store: &Store, id: &str, identity: &[u8; 32]) -> Result<Snapshot, StoreError> {
    store.conn().execute(
        "INSERT INTO contacts (id, identity, name, created_at) VALUES (?1, ?2, ?1, 1)",
        params![id, identity],
    )?;
    by_identity(store.conn(), identity)?.ok_or(StoreError::Db)
}

fn verification_on(store: &Store) -> Result<(Verification, Option<u64>), StoreError> {
    let Some(ContactDetails::Ok {
        contact,
        verified_at,
        ..
    }) = contacts::details_by_id(store.conn(), "Ben")?
    else {
        return Err(StoreError::Db);
    };
    Ok((contact.verification, verified_at))
}

#[test]
fn a_moved_handle_survives_a_racing_refresh_and_is_not_looked_up_again() -> Result<(), StoreError> {
    let directory = tempfile::tempdir().map_err(|_| StoreError::Db)?;
    let mut store = Store::open(&directory.path().join("contacts.db"), &[4; 32])?;
    let ben = contact(&store, "Ben", &BEN)?;
    let cal = contact(&store, "Cal", &CAL)?;
    store.tx(|tx| {
        assert!(set_lookup(tx, &ben, "ben", 1, Lookup::Same(binding(2)))?);
        Ok(())
    })?;
    let before = for_handle(store.conn(), "ben")?.ok_or(StoreError::Db)?;
    assert_eq!(
        due_lookups(store.conn(), DAY + 1, 1)?,
        std::slice::from_ref(&before)
    );
    store.tx(|tx| {
        // The identical proof updates cadence without changing the projection.
        assert!(!set_lookup(
            tx,
            &before,
            "ben",
            DAY + 1,
            Lookup::Same(binding(2))
        )?);
        Ok(())
    })?;
    store.tx(|tx| {
        let evidence = Lookup::Moved {
            key: CAL,
            binding: binding(6),
        };
        assert!(set_lookup(tx, &before, "ben", DAY + 2, evidence)?);
        assert!(set_lookup(
            tx,
            &cal,
            "ben",
            DAY + 2,
            Lookup::Same(binding(6))
        )?);
        assert!(!set_lookup(
            tx,
            &before,
            "ben",
            DAY + 3,
            Lookup::Same(binding(2))
        )?);
        Ok(())
    })?;
    let owner = for_handle(store.conn(), "ben")?.ok_or(StoreError::Db)?;
    assert_eq!(owner.id, "Cal");
    assert_eq!(due_lookups(store.conn(), 2 * DAY + 2, 1)?, [owner]);
    let moved = contacts::by_id(store.conn(), "Ben")?.ok_or(StoreError::Db)?;
    assert_eq!(moved.verification, Verification::Changed);
    assert_eq!(moved.handle, None);
    assert_eq!(moved.moved_handle.as_deref(), Some("ben"));
    let evidence = store.conn().query_row(
        "SELECT changed_key, changed_slot, changed_index FROM contacts WHERE id = 'Ben'",
        [],
        |row| {
            Ok((
                row.get::<_, [u8; 32]>(0)?,
                row.get::<_, [u8; 32]>(1)?,
                crate::store::read_uint(row, 2)?,
            ))
        },
    )?;
    assert_eq!(evidence, (CAL, binding(6).slot, 6));
    store.tx(|tx| {
        contacts::set_verified(tx, "Ben", &BEN, 2 * DAY + 3)?;
        clear_changed(tx, "Ben")
    })?;
    let compared = contacts::by_id(store.conn(), "Ben")?.ok_or(StoreError::Db)?;
    assert_eq!(compared.verification, Verification::Verified);
    assert_eq!(compared.moved_handle, None);
    Ok(())
}

#[test]
fn an_unproved_absence_preserves_trust_and_a_proved_free_ends_only_automatic()
-> Result<(), StoreError> {
    let directory = tempfile::tempdir().map_err(|_| StoreError::Db)?;
    let mut store = Store::open(&directory.path().join("contacts.db"), &[4; 32])?;
    let ben = contact(&store, "Ben", &BEN)?;
    contacts::requests::hint(store.conn(), &BEN, "ben")?;
    assert_eq!(verification_on(&store)?, (Verification::Unverified, None));
    store.tx(|tx| {
        assert!(set_lookup(tx, &ben, "ben", 1, Lookup::Same(binding(2)))?);
        Ok(())
    })?;
    let anchored = for_handle(store.conn(), "ben")?.ok_or(StoreError::Db)?;
    store.tx(|tx| {
        defer_lookup(tx, &anchored, 2)?;
        let wrong_slot = Binding {
            slot: [8; 32],
            index: 5,
        };
        assert!(!set_lookup(
            tx,
            &anchored,
            "ben",
            3,
            Lookup::Freed(wrong_slot)
        )?);
        Ok(())
    })?;
    let verified = contacts::by_id(store.conn(), "Ben")?.ok_or(StoreError::Db)?;
    assert_eq!(verified.verification, Verification::Automatic);
    assert_eq!(verification_on(&store)?, (Verification::Automatic, Some(1)));
    assert!(due_lookups(store.conn(), DAY + 1, 1)?.is_empty());
    store.tx(|tx| {
        contacts::set_verified(tx, "Ben", &BEN, 4)?;
        Ok(())
    })?;
    assert_eq!(verification_on(&store)?, (Verification::Verified, Some(4)));
    store.tx(|tx| {
        assert!(set_lookup(
            tx,
            &anchored,
            "ben",
            5,
            Lookup::Freed(binding(5))
        )?);
        assert!(!set_lookup(
            tx,
            &anchored,
            "ben",
            6,
            Lookup::Same(binding(2))
        )?);
        Ok(())
    })?;
    let freed = contacts::by_id(store.conn(), "Ben")?.ok_or(StoreError::Db)?;
    assert_eq!(freed.verification, Verification::Verified);
    assert_eq!(freed.handle.as_deref(), Some("ben"));
    assert_eq!(freed.moved_handle, None);
    assert_eq!(verification_on(&store)?, (Verification::Verified, Some(4)));
    contacts::clear_verified(store.conn(), "Ben")?;
    let freed = contacts::by_id(store.conn(), "Ben")?.ok_or(StoreError::Db)?;
    assert_eq!(freed.verification, Verification::Unverified);
    assert_eq!(verification_on(&store)?, (Verification::Unverified, None));
    let watched = watched_contacts(store.conn())?;
    assert_eq!(
        watched.first().and_then(|row| row.binding),
        Some(binding(5))
    );
    Ok(())
}

#[test]
fn a_dismissed_key_change_returns_with_the_next_change() -> Result<(), StoreError> {
    let directory = tempfile::tempdir().map_err(|_| StoreError::Db)?;
    let mut store = Store::open(&directory.path().join("contacts.db"), &[4; 32])?;
    let ben = contact(&store, "Ben", &BEN)?;
    chats::insert(
        store.conn(),
        &chats::NewChat {
            id: "direct",
            mls_group_id: b"plain direct",
            group_id: Some("direct@cell"),
            peer_identity: Some(&BEN),
            name_from_invite: None,
            kind: ChatKind::Person,
        },
        1,
    )?;
    contacts::set_chat(store.conn(), &BEN, "direct")?;
    store.tx(|tx| {
        assert!(set_lookup(tx, &ben, "ben", 1, Lookup::Same(binding(2)))?);
        contacts::set_verified(tx, "Ben", &BEN, 2)
    })?;
    let ben = for_handle(store.conn(), "ben")?.ok_or(StoreError::Db)?;
    store.tx(|tx| {
        let moved = Lookup::Moved {
            key: CAL,
            binding: binding(4),
        };
        assert!(set_lookup(tx, &ben, "ben", 3, moved)?);
        Ok(())
    })?;

    let read_seen = |store: &Store| -> Result<bool, StoreError> {
        let chat = chats::by_id(store.conn(), "direct")?.ok_or(StoreError::Db)?;
        assert!(chat.key_changed);
        Ok(chat.key_change_seen)
    };
    let read_successor = |store: &Store| -> Result<[u8; 32], StoreError> {
        Ok(store.conn().query_row(
            "SELECT changed_key FROM contacts WHERE id = 'Ben'",
            [],
            |row| row.get(0),
        )?)
    };
    assert!(!read_seen(&store)?);
    assert!(contacts::set_changed_seen(store.conn(), "Ben")?);
    assert!(read_seen(&store)?);
    assert_eq!(read_successor(&store)?, CAL);
    assert_eq!(verification_on(&store)?, (Verification::Changed, None));

    let sibling_move = |index, key| ContactHandleFrame {
        identity: BEN,
        proof: ContactHandleProof {
            handle: "ben".into(),
            slot: binding(index).slot,
            index,
            at: index,
            status: ContactHandleStatus::Moved { key },
        },
    };
    store.tx(|tx| {
        assert_eq!(merge(tx, &sibling_move(4, CAL))?, (false, false));
        assert_eq!(merge(tx, &sibling_move(3, [5; 32]))?, (false, false));
        Ok(())
    })?;
    assert!(read_seen(&store)?);
    assert_eq!(read_successor(&store)?, CAL);
    store.tx(|tx| {
        assert_eq!(merge(tx, &sibling_move(6, [5; 32]))?, (true, true));
        Ok(())
    })?;
    assert!(!read_seen(&store)?);
    assert_eq!(read_successor(&store)?, [5; 32]);
    assert!(contacts::set_changed_seen(store.conn(), "Ben")?);

    // The same person can prove another handle without clearing the first
    // warning. A raced lookup may not displace this newer, freed binding.
    let ben = by_identity(store.conn(), &BEN)?.ok_or(StoreError::Db)?;
    let new_binding = |index| Binding {
        slot: [8; 32],
        index,
    };
    store.tx(|tx| {
        assert!(set_lookup(
            tx,
            &ben,
            "ben_new",
            7,
            Lookup::Same(new_binding(7))
        )?);
        Ok(())
    })?;
    assert_eq!(verification_on(&store)?, (Verification::Changed, None));
    let ben = for_handle(store.conn(), "ben_new")?.ok_or(StoreError::Db)?;
    let moved = |index| Lookup::Moved {
        key: CAL,
        binding: new_binding(index),
    };
    store.tx(|tx| {
        assert!(set_lookup(
            tx,
            &ben,
            "ben_new",
            9,
            Lookup::Freed(new_binding(9))
        )?);
        assert!(!set_lookup(tx, &ben, "ben_new", 9, moved(8))?);
        Ok(())
    })?;
    assert!(read_seen(&store)?);
    assert_eq!(read_successor(&store)?, [5; 32]);
    store.tx(|tx| {
        assert!(set_lookup(tx, &ben, "ben_new", 10, moved(10))?);
        Ok(())
    })?;
    assert!(!read_seen(&store)?);
    assert_eq!(read_successor(&store)?, CAL);
    Ok(())
}
