//! Regression tests for the encrypted store's profile photo rules (envelopes.md E1–E2).

use rusqlite::Connection;

use super::*;
use crate::blob::BlobRef;
use crate::outcome::ChatKind;
use crate::store::chats::{self, Chat, NewChat};
use crate::store::schema;

fn database() -> Result<(Connection, Chat), StoreError> {
    let mut conn = Connection::open_in_memory()?;
    conn.execute_batch("PRAGMA foreign_keys = ON")?;
    schema::migrate(&mut conn)?;
    chats::insert(
        &conn,
        &NewChat {
            id: "room",
            group_id: Some("relay"),
            mls_group_id: b"mls",
            peer_identity: None,
            name_from_invite: None,
            kind: ChatKind::Group,
        },
        1,
    )?;
    let chat = chats::by_id(&conn, "room")?.ok_or(StoreError::Db)?;
    Ok((conn, chat))
}

fn stamp(stamp: i64, event: &str) -> PhotoStamp {
    PhotoStamp {
        stamp,
        event: event.to_owned(),
    }
}

fn blob(id: &str) -> BlobRef {
    BlobRef {
        blob_id: id.to_owned(),
        key: [42; 32],
        digest: Some([7; 32]),
        plain_len: 120,
    }
}

#[test]
fn delayed_photo_does_not_undo_removal_or_rebind_its_url() -> Result<(), StoreError> {
    let (conn, chat) = database()?;
    let first = stamp(9, "alpha");
    let clear = stamp(9, "beta");
    let relay = blob("initial");
    assert!(accept(&conn, &chat, "peer", &first, Some(&relay))?);
    let pending = download(&conn, 0)?.ok_or(StoreError::Db)?;
    assert!(accept(&conn, &chat, "peer", &clear, None)?);
    assert!(!finish(&conn, &pending, Some(b"older bytes"))?);
    assert!(!accept(
        &conn,
        &chat,
        "peer",
        &first,
        Some(&blob("replacement"))
    )?);
    assert!(!accept(
        &conn,
        &chat,
        "peer",
        &clear,
        Some(&blob("replacement"))
    )?);
    assert!(!accept(
        &conn,
        &chat,
        "peer",
        &stamp(10, "alpha"),
        Some(&relay)
    )?);
    assert_eq!(cached_stamp(&conn, "room", "peer")?, None);
    Ok(())
}

#[test]
fn new_relay_can_replace_gone_but_a_replay_cannot_replace_the_new_relay() -> Result<(), StoreError>
{
    let (conn, chat) = database()?;
    let version = stamp(7, "photo");
    let old = blob("old");
    let new = blob("new");
    assert!(accept(&conn, &chat, "peer", &version, Some(&old))?);
    let first = download(&conn, 0)?.ok_or(StoreError::Db)?;
    assert!(!finish(&conn, &first, None)?);
    assert!(download(&conn, 0)?.is_none());
    assert!(accept(&conn, &chat, "peer", &version, Some(&new))?);
    assert!(!accept(&conn, &chat, "peer", &version, Some(&old))?);
    assert!(!finish(&conn, &first, Some(b"stale bytes"))?);
    let replacement = download(&conn, 0)?.ok_or(StoreError::Db)?;
    assert!(finish(&conn, &replacement, Some(b"new bytes"))?);
    assert!(!accept(
        &conn,
        &chat,
        "peer",
        &version,
        Some(&blob("renewal"))
    )?);
    assert_eq!(
        photo_bytes(&conn, "room", "peer", "photo")?,
        Some(b"new bytes".to_vec())
    );
    assert_eq!(photo_bytes(&conn, "room", "other peer", "photo")?, None);
    Ok(())
}

#[test]
fn replacing_work_preserves_newest_master_and_membership_replay() -> Result<(), StoreError> {
    let (conn, _) = database()?;
    let first = stamp(9, "alpha");
    set_local(&conn, &first, Some(b"older"), true)?;
    enqueue_all(&conn, true)?;
    let old = job(&conn, 0)?.ok_or(StoreError::Db)?;
    let next = next_version(&conn, 3)?;
    assert!(next > first);
    set_local(&conn, &next, Some(b"current"), true)?;
    enqueue_all(&conn, true)?;
    assert!(!job_is_current(&conn, &old)?);
    assert_eq!(local_bytes(&conn, "alpha")?, None);
    assert_eq!(local_bytes(&conn, &next.event)?, Some(b"current".to_vec()));
    assert!(!may_receive_local(&conn, &stamp(11, "alpha"))?);
    let before_membership = job(&conn, 0)?.ok_or(StoreError::Db)?;
    enqueue(&conn, "room")?;
    assert!(!job_is_current(&conn, &before_membership)?);
    complete(&conn, &before_membership)?;
    assert_eq!(job(&conn, 0)?.ok_or(StoreError::Db)?.version, next);
    Ok(())
}
