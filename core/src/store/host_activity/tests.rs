//! Local host read isolation and independent timeline/answer ordering (ARCHITECTURE.md §6).

#[path = "tests/verdicts.rs"]
mod verdicts;

use rusqlite::Connection;

use super::*;
use crate::outcome::ChatKind;
use crate::store::{asks, chats, members, messages, schema};

const HOST: [u8; 32] = [1; 32];
const HUMAN: [u8; 32] = [2; 32];
const OTHER_AGENT: [u8; 32] = [3; 32];

fn store() -> Result<Connection, StoreError> {
    let mut conn = Connection::open_in_memory()?;
    conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    schema::migrate(&mut conn)?;
    for chat_id in ["a", "b"] {
        chats::insert(
            &conn,
            &chats::NewChat {
                id: chat_id,
                mls_group_id: chat_id.as_bytes(),
                group_id: Some(chat_id),
                peer_identity: None,
                name_from_invite: None,
                kind: ChatKind::Group,
            },
            10,
        )?;
        members::replace_all(
            &conn,
            chat_id,
            &[],
            &[
                members::Member {
                    identity: HOST,
                    name: None,
                    kind: members::MemberKind::Agent,
                    admin: false,
                },
                members::Member {
                    identity: HUMAN,
                    name: Some("Jordan".to_owned()),
                    kind: members::MemberKind::Person,
                    admin: true,
                },
                members::Member {
                    identity: OTHER_AGENT,
                    name: None,
                    kind: members::MemberKind::Agent,
                    admin: false,
                },
            ],
            10,
        )?;
    }
    Ok(conn)
}

fn text(
    conn: &Connection,
    chat_id: &str,
    id: &str,
    mine: bool,
) -> Result<messages::Stored, StoreError> {
    text_with_meta(conn, chat_id, id, mine, None, false)
}

fn text_with_meta(
    conn: &Connection,
    chat_id: &str,
    id: &str,
    mine: bool,
    reply_to: Option<&str>,
    mentions_me: bool,
) -> Result<messages::Stored, StoreError> {
    messages::insert(
        conn,
        chat_id,
        messages::Message {
            id: id.to_owned(),
            mine,
            text: id.to_owned(),
            at: 10,
            state: if mine {
                messages::State::Sent
            } else {
                messages::State::Received
            },
            system: None,
            sender: (!mine).then_some(HUMAN),
            reply_to: reply_to.map(str::to_owned),
            forwarded: false,
            mentions_me,
            edited_at: None,
            edit_event: None,
            retracted: false,
            expires_at: None,
        },
    )?
    .ok_or(StoreError::Db)
}

#[test]
fn forward_reads_keep_rejoins_replies_and_removed_rows_out_of_scope() -> Result<(), StoreError> {
    let conn = store()?;
    text(&conn, "a", "before", false)?;
    text(&conn, "b", "elsewhere", false)?;
    let boundary = messages::system_line(&conn, "a", messages::System::Rejoined, 11)?.rowid;
    let first = text_with_meta(&conn, "a", "one", false, Some("elsewhere"), true)?;
    let second = text_with_meta(&conn, "a", "two", false, Some("before"), false)?;
    text_with_meta(&conn, "a", "mine", true, Some("two"), false)?;

    let floor = joined_after(&conn, "a")?;
    assert_eq!(floor, boundary);
    assert!(!message_visible(&conn, "a", "before")?);
    assert!(!message_visible(&conn, "a", "elsewhere")?);
    assert!(message_visible(&conn, "a", "one")?);
    let page = messages(
        &conn,
        "a",
        &HOST,
        floor,
        0,
        MessageFilter {
            limit: Some(1),
            ..MessageFilter::default()
        },
    )?;
    assert_eq!(
        page.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
        ["one"]
    );
    assert!(page[0].mentions_me);
    assert!(page[0].reply_to.is_none());
    let page = messages(
        &conn,
        "a",
        &HOST,
        floor,
        first.rowid,
        MessageFilter {
            limit: Some(2),
            ..MessageFilter::default()
        },
    )?;
    assert_eq!(
        page.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
        ["two", "mine"]
    );
    assert!(page[0].reply_to.is_none());
    assert_eq!(page[1].reply_to.as_deref(), Some("two"));
    assert!(
        messages(
            &conn,
            "a",
            &HOST,
            floor,
            second.rowid,
            MessageFilter::default()
        )?
        .is_empty()
    );

    let (cursor, _) = watermarks(&conn)?;
    chats::delete(&conn, "a")?;
    let fresh = text(&conn, "b", "fresh", false)?;
    assert!(fresh.rowid > cursor);
    Ok(())
}

#[test]
fn an_old_ask_can_wake_wait_twice_but_only_with_confirmed_choices() -> Result<(), StoreError> {
    let conn = store()?;
    let ask = text(&conn, "a", "ask", true)?;
    for chat_id in ["a", "b"] {
        let message = if chat_id == "a" {
            ask.clone()
        } else {
            text(&conn, "b", "ask", true)?
        };
        asks::insert(
            &conn,
            chat_id,
            &message.message,
            &HOST,
            true,
            &["Yes".into(), "No".into()],
        )?;
    }
    let (message_cursor, activity_cursor) = watermarks(&conn)?;
    let deliver = |chat_id, at, event_id, option, from_agent| {
        answer(
            &conn,
            Answer {
                chat_id,
                ask_id: "ask",
                event_id,
                sender: &HUMAN,
                from_agent,
                me: &HOST,
                option,
                at,
            },
        )
    };
    let yes = asks::Answer {
        option: 0,
        sent_at: 11,
        event_id: "yes".into(),
    };
    assert!(asks::answer(&conn, "a", "ask", &HUMAN, false, &yes)?);
    assert!(!deliver("b", 11, "yes", 0, false)?);
    assert!(!deliver("a", 11, "yes", 0, true)?);
    assert!(!deliver("a", 11, "yes", 1, false)?);
    assert!(deliver("a", 11, "yes", 0, false)?);
    assert!(!deliver("a", 11, "yes", 0, false)?);
    let first = answers(&conn, "a", &HOST, 0, activity_cursor)?;
    assert_eq!(
        first
            .iter()
            .map(|row| row.option.as_str())
            .collect::<Vec<_>>(),
        ["Yes"]
    );

    let no = asks::Answer {
        option: 1,
        sent_at: 12,
        event_id: "no".into(),
    };
    assert!(asks::answer(&conn, "a", "ask", &HUMAN, false, &no)?);
    assert!(!deliver("a", 11, "yes", 0, false)?);
    assert!(deliver("a", 12, "no", 1, false)?);
    let second = answers(&conn, "a", &HOST, 0, first[0].seq)?;
    assert_eq!(
        second
            .iter()
            .map(|row| row.option.as_str())
            .collect::<Vec<_>>(),
        ["No"]
    );
    assert_eq!(watermarks(&conn)?.0, message_cursor);
    assert!(answers(&conn, "a", &HOST, ask.rowid, activity_cursor)?.is_empty());
    Ok(())
}

#[test]
fn mentions_only_paginates_visible_rows_and_hides_filtered_reply_targets() -> Result<(), StoreError>
{
    let conn = store()?;
    text(&conn, "a", "hidden", false)?;
    let first = text_with_meta(&conn, "a", "first", false, Some("hidden"), true)?;
    text(&conn, "a", "another_hidden", false)?;
    text_with_meta(&conn, "a", "second", false, Some("first"), true)?;

    let page = |since| {
        messages(
            &conn,
            "a",
            &HOST,
            0,
            since,
            MessageFilter {
                limit: Some(1),
                mentions_only: true,
                agents_answer_people_only: false,
            },
        )
    };
    let head = page(0)?;
    assert_eq!(head[0].id, "first");
    assert_eq!(head[0].order, first.rowid);
    assert!(head[0].reply_to.is_none());
    let next = page(head[0].order)?;
    assert_eq!(next[0].id, "second");
    assert_eq!(next[0].reply_to.as_deref(), Some("first"));
    assert!(page(next[0].order)?.is_empty());
    Ok(())
}

#[test]
fn agents_answer_people_only_skips_agents_unless_they_mention_the_host() -> Result<(), StoreError> {
    let conn = store()?;
    text(&conn, "a", "agent_quiet", false)?;
    text_with_meta(
        &conn,
        "a",
        "agent_mention",
        false,
        Some("agent_quiet"),
        true,
    )?;
    text(&conn, "a", "person", false)?;
    conn.execute(
        "UPDATE messages SET sender = ?1 WHERE id IN ('agent_quiet', 'agent_mention')",
        [OTHER_AGENT.as_slice()],
    )?;
    let wait = |mentions_only| {
        messages(
            &conn,
            "a",
            &HOST,
            0,
            0,
            MessageFilter {
                limit: None,
                mentions_only,
                agents_answer_people_only: true,
            },
        )
    };
    let rows = wait(false)?;
    assert_eq!(
        rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
        ["agent_mention", "person"]
    );
    assert!(rows[0].reply_to.is_none());
    let combined = wait(true)?;
    assert_eq!(
        combined
            .iter()
            .map(|row| row.id.as_str())
            .collect::<Vec<_>>(),
        ["agent_mention"]
    );
    let read = messages(
        &conn,
        "a",
        &HOST,
        0,
        0,
        MessageFilter {
            limit: Some(1),
            ..MessageFilter::default()
        },
    )?;
    assert_eq!(read[0].id, "agent_quiet");
    Ok(())
}
