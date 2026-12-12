//! Encrypted store migration fixtures (docs/guidelines/envelopes.md E2).

mod media_cache;
mod mentions;
mod own_binding;
mod pre_removal;
mod retired_rows;
mod search;
use rusqlite::{Connection, params};

use super::{MIGRATIONS, migrate};
use crate::outcome::Verification;
use crate::store::{Store, StoreError, account, chats, contacts, keylog};

#[test]
fn a_store_from_version_one_keeps_its_unread_counts() -> Result<(), StoreError> {
    let mut conn = Connection::open_in_memory()?;
    conn.execute_batch(MIGRATIONS[0])?;
    conn.execute_batch("PRAGMA user_version = 1")?;
    for (id, unread) in [("a", 2), ("b", 0), ("c", 0)] {
        conn.execute(
            "INSERT INTO chats (id, group_id, mls_group_id, unread, created_at, updated_at)
             VALUES (?1, ?1, CAST(?1 AS BLOB), ?2, 0, 0)",
            params![id, unread],
        )?;
    }
    for (chat, id, mine) in [
        ("a", "1", false),
        ("a", "2", true),
        ("a", "3", false),
        ("a", "4", false),
        ("b", "1", false),
    ] {
        conn.execute(
            "INSERT INTO messages (chat_id, id, mine, text, at, state)
             VALUES (?1, ?2, ?3, 'x', 1, 'received')",
            params![chat, id, mine],
        )?;
    }
    migrate(&mut conn)?;
    let unread = |id: &str| -> Result<u32, StoreError> {
        Ok(chats::by_id(&conn, id)?.map_or(u32::MAX, |chat| chat.unread))
    };
    assert_eq!((unread("a")?, unread("b")?, unread("c")?), (2, 0, 0));
    Ok(())
}

#[test]
fn a_pre_contact_store_adopts_its_existing_person_chat() -> Result<(), StoreError> {
    let mut conn = Connection::open_in_memory()?;
    for migration in &MIGRATIONS[..8] {
        conn.execute_batch(migration)?;
    }
    conn.execute_batch("PRAGMA user_version = 8")?;
    let identity = [3; 32];
    conn.execute(
        "INSERT INTO chats (id, group_id, mls_group_id, peer_identity, name, created_at, updated_at)
         VALUES ('chat', 'group', x'01', ?1, 'Ben', 12, 34)",
        params![identity.as_slice()],
    )?;
    migrate(&mut conn)?;
    contacts::adopt_chats(&conn)?;
    let contact = contacts::by_id(&conn, &crate::member_id(&identity))?;
    assert!(contact.is_some_and(|contact| {
        contact.name.as_deref() == Some("Ben") && contact.chat_id.as_deref() == Some("chat")
    }));
    Ok(())
}

#[test]
fn enabling_key_log_on_an_encrypted_store_keeps_existing_manual_verification()
-> Result<(), StoreError> {
    let directory = tempfile::tempdir().map_err(|_| StoreError::Db)?;
    let path = directory.path().join("store.db");
    let key = [7; 32];
    let identity = [4; 32];
    let version = MIGRATIONS
        .iter()
        .position(|migration| *migration == keylog::MIGRATION)
        .ok_or(StoreError::Db)?;
    {
        let conn = Connection::open(&path)?;
        conn.execute_batch(&format!("PRAGMA key = \"x'{}'\";", "07".repeat(32)))?;
        for migration in &MIGRATIONS[..version] {
            conn.execute_batch(migration)?;
        }
        conn.pragma_update(None, "user_version", version as i64)?;
        account::insert(&conn, "Ana", "cell.test", 0)?;
        conn.execute(
            "INSERT INTO contacts (id, identity, name, created_at) VALUES ('ben', ?1, 'Ben', 1)",
            [identity.as_slice()],
        )?;
        contacts::set_verified(&conn, "ben", &identity, 2)?;
    }
    let store = Store::open(&path, &key)?;
    assert!(keylog::get(store.conn())?.is_none());
    assert_eq!(
        keylog::handle_state(store.conn())?,
        keylog::HandleState::default()
    );
    let ben = contacts::by_id(store.conn(), "ben")?.ok_or(StoreError::Db)?;
    assert_eq!(ben.verification, Verification::Verified);
    assert_eq!((ben.handle, ben.moved_handle), (None, None));
    Ok(())
}
