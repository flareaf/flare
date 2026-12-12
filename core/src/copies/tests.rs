//! Each one-copy signal, true and false, against an in-memory store
//! (docs/guidelines/app.md F2, F6; envelopes.md E2).

use std::path::Path;

use rusqlite::Connection;

use crate::outcome::ChatKind;
use crate::store::{Store, StoreError, chats, copies, messages};

const DAY: u64 = 86_400_000;
const NOON: u64 = 20_000 * DAY + DAY / 2;

fn store() -> Result<Store, StoreError> {
    Store::open(Path::new(":memory:"), &[9; 32])
}

fn chat(conn: &Connection, id: &str, kind: ChatKind) -> Result<(), StoreError> {
    chats::insert(
        conn,
        &chats::NewChat {
            id,
            mls_group_id: id.as_bytes(),
            group_id: Some(id),
            peer_identity: None,
            name_from_invite: None,
            kind,
        },
        1,
    )?;
    Ok(())
}

fn put(conn: &Connection, chat: &str, id: &str, mine: bool, at: u64) -> Result<(), StoreError> {
    message(conn, chat, id, mine, at, None)
}

fn message(
    conn: &Connection,
    chat: &str,
    id: &str,
    mine: bool,
    at: u64,
    system: Option<messages::System>,
) -> Result<(), StoreError> {
    messages::insert(
        conn,
        chat,
        messages::Message {
            id: id.into(),
            mine,
            text: "hi".into(),
            at,
            state: if mine {
                messages::State::Sent
            } else {
                messages::State::Received
            },
            system,
            sender: (!mine).then_some([8; 32]),
            reply_to: None,
            forwarded: false,
            mentions_me: false,
            edited_at: None,
            edit_event: None,
            retracted: false,
            expires_at: None,
        },
    )?
    .ok_or(StoreError::Db)?;
    Ok(())
}

#[test]
fn no_messages_is_no_mutual_reply() -> Result<(), StoreError> {
    let store = store()?;
    chat(store.conn(), "a", ChatKind::Person)?;
    assert!(!copies::mutual_reply(store.conn())?);
    assert_eq!(copies::active_days(store.conn())?, 0);
    Ok(())
}

#[test]
fn only_my_messages_is_no_mutual_reply() -> Result<(), StoreError> {
    let store = store()?;
    let conn = store.conn();
    chat(conn, "a", ChatKind::Person)?;
    put(conn, "a", "1", true, NOON)?;
    put(conn, "a", "2", true, NOON + 1)?;
    assert!(!copies::mutual_reply(conn)?);
    Ok(())
}

#[test]
fn mine_and_theirs_in_one_chat_is_a_mutual_reply() -> Result<(), StoreError> {
    let store = store()?;
    let conn = store.conn();
    chat(conn, "a", ChatKind::Group)?;
    put(conn, "a", "1", true, NOON)?;
    put(conn, "a", "2", false, NOON + 1)?;
    assert!(copies::mutual_reply(conn)?);
    Ok(())
}

#[test]
fn mine_and_theirs_in_different_chats_is_no_mutual_reply() -> Result<(), StoreError> {
    let store = store()?;
    let conn = store.conn();
    chat(conn, "a", ChatKind::Person)?;
    chat(conn, "b", ChatKind::Person)?;
    put(conn, "a", "1", true, NOON)?;
    put(conn, "b", "2", false, NOON)?;
    assert!(!copies::mutual_reply(conn)?);
    Ok(())
}

#[test]
fn system_rows_are_ignored() -> Result<(), StoreError> {
    let store = store()?;
    let conn = store.conn();
    chat(conn, "a", ChatKind::Group)?;
    put(conn, "a", "1", true, NOON)?;
    message(
        conn,
        "a",
        "2",
        false,
        NOON + DAY,
        Some(messages::System::Reset),
    )?;
    assert!(!copies::mutual_reply(conn)?);
    assert_eq!(copies::active_days(conn)?, 1);
    Ok(())
}

#[test]
fn active_days_count_utc_calendar_days() -> Result<(), StoreError> {
    let store = store()?;
    let conn = store.conn();
    chat(conn, "a", ChatKind::Person)?;
    put(conn, "a", "1", true, NOON)?;
    put(conn, "a", "2", false, NOON + DAY / 4)?;
    assert_eq!(copies::active_days(conn)?, 1);
    put(conn, "a", "3", true, NOON + DAY)?;
    assert_eq!(copies::active_days(conn)?, 2);
    Ok(())
}

#[test]
fn an_agent_chat_does_not_count() -> Result<(), StoreError> {
    let store = store()?;
    let conn = store.conn();
    chat(conn, "a", ChatKind::Agent)?;
    put(conn, "a", "1", true, NOON)?;
    put(conn, "a", "2", false, NOON + DAY)?;
    assert!(!copies::mutual_reply(conn)?);
    assert_eq!(copies::active_days(conn)?, 0);
    Ok(())
}

#[test]
fn only_an_active_agent_is_paired() -> Result<(), StoreError> {
    let store = store()?;
    let conn = store.conn();
    let agent = |id: &str, key: u8, state: &str| {
        conn.execute(
            "INSERT INTO agents (id, agent_key, label, credential_expires_at, state,
                 needs_renewal, expires_at, approved_on, created_at)
             VALUES (?1, ?2, 'Helper', 1, ?3, 0, 100, 'phone', 1)",
            rusqlite::params![id, [key; 32].as_slice(), state],
        )
    };
    assert!(!copies::agent_paired(conn, 50)?);
    agent("joining", 1, "joining")?;
    agent("revoked", 2, "revoked")?;
    assert!(!copies::agent_paired(conn, 50)?);
    agent("active", 3, "active")?;
    assert!(copies::agent_paired(conn, 50)?);
    assert!(copies::agent_paired(conn, 99)?);
    Ok(())
}

#[test]
fn an_active_agent_past_its_expiry_is_not_paired() -> Result<(), StoreError> {
    let store = store()?;
    let conn = store.conn();
    conn.execute(
        "INSERT INTO agents (id, agent_key, label, credential_expires_at, state,
             needs_renewal, expires_at, approved_on, created_at)
         VALUES ('a', ?1, 'Helper', 1, 'active', 0, 100, 'phone', 1)",
        [[3u8; 32].as_slice()],
    )?;
    assert!(copies::agent_paired(conn, 99)?);
    assert!(!copies::agent_paired(conn, 100)?);
    assert!(!copies::agent_paired(conn, 101)?);
    Ok(())
}

fn engagement(conn: &Connection, chat: &str, role: &str) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO engagements (mls_id, selector, host, secret, key, role, state,
             seat_open, announce, opened_at, closes_at)
         VALUES (?1, 's', 'h', ?2, ?2, ?3, 'joined', 0, 0, 1, 2)",
        rusqlite::params![chat.as_bytes(), [4u8; 32].as_slice(), role],
    )?;
    Ok(())
}

#[test]
fn an_open_client_engagement_is_no_conversation() -> Result<(), StoreError> {
    let store = store()?;
    let conn = store.conn();
    chat(conn, "e", ChatKind::Group)?;
    engagement(conn, "e", "client")?;
    put(conn, "e", "1", true, NOON)?;
    put(conn, "e", "2", false, NOON + DAY)?;
    assert!(!copies::mutual_reply(conn)?);
    assert_eq!(copies::active_days(conn)?, 0);

    chat(conn, "s", ChatKind::Group)?;
    engagement(conn, "s", "sponsor")?;
    put(conn, "s", "3", true, NOON)?;
    put(conn, "s", "4", false, NOON + DAY)?;
    assert!(copies::mutual_reply(conn)?);
    assert_eq!(copies::active_days(conn)?, 2);
    Ok(())
}

#[test]
fn two_dismissals_count_two() -> Result<(), StoreError> {
    let store = store()?;
    let conn = store.conn();
    assert_eq!(copies::dismissals(conn)?, (0, None));
    copies::dismiss(conn, 5)?;
    copies::dismiss(conn, 9)?;
    assert_eq!(copies::dismissals(conn)?, (2, Some(9)));
    Ok(())
}
