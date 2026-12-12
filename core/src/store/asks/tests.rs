//! A failed answer reveals the latest surviving choice, never stale history
//! (docs/guidelines/envelopes.md E2; ARCHITECTURE.md §6, Q3).

use super::*;
use crate::outcome::ChatKind;
use crate::store::{chats, schema};

const ME: [u8; 32] = [1; 32];
const PEER: [u8; 32] = [2; 32];

fn room() -> Result<Connection, StoreError> {
    let mut conn = Connection::open_in_memory()?;
    conn.execute_batch("PRAGMA foreign_keys = ON")?;
    schema::migrate(&mut conn)?;
    chats::insert(
        &conn,
        &chats::NewChat {
            id: "chat",
            mls_group_id: &[0],
            group_id: Some("group"),
            peer_identity: Some(&PEER),
            name_from_invite: Some("Ana"),
            kind: ChatKind::Person,
        },
        1,
    )?;
    let stored = messages::insert(
        &conn,
        "chat",
        messages::Message {
            id: "ask".into(),
            mine: false,
            text: "Lunch?".into(),
            at: 1,
            state: messages::State::Received,
            system: None,
            sender: Some(PEER),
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
    insert(
        &conn,
        "chat",
        &stored.message,
        &PEER,
        false,
        &["Yes".into(), "No".into()],
    )?;
    Ok(conn)
}

fn vote(id: &str, sent_at: u64, option: u32) -> Answer {
    Answer {
        option,
        sent_at,
        event_id: id.into(),
    }
}

fn envelope(answer: &Answer) -> Envelope {
    Envelope::new(
        answer.event_id.clone(),
        answer.sent_at,
        Body::AskAnswer {
            ask: "ask".into(),
            option: answer.option,
        },
    )
}

fn own_choice(conn: &Connection) -> Result<Option<u32>, StoreError> {
    let mut mine = None;
    each_answer(conn, "chat", "ask", &ME, |answer| {
        if answer.mine {
            mine = Some(answer.option);
        }
    })?;
    Ok(mine)
}

#[test]
fn terminal_failures_reveal_the_latest_surviving_choice() -> Result<(), StoreError> {
    let conn = room()?;
    // An agent's key is not an answer on my behalf, even if its bytes match.
    answer(&conn, "chat", "ask", &ME, true, &vote("agent", 5, 1))?;
    assert_eq!(
        needing(&conn, &ME, 0, 10, 1, i64::MIN)?[0]
            .from_name
            .as_deref(),
        Some("Ana")
    );
    let first = vote("first", 4, 1);
    let latest = vote("latest", 6, 0);
    queue_answer(&conn, "chat", "ask", &ME, &first)?;
    queue_answer(&conn, "chat", "ask", &ME, &latest)?;
    assert_eq!(own_choice(&conn)?, Some(0));
    assert!(needing(&conn, &ME, 0, 10, 1, i64::MIN)?.is_empty());

    let wrong = vote("latest", 6, 1);
    assert_eq!(
        settle_answer(&conn, "chat", &ME, &envelope(&wrong), false)?,
        None
    );
    assert_eq!(
        settle_answer(&conn, "chat", &ME, &envelope(&first), true)?,
        None
    );
    assert_eq!(own_choice(&conn)?, Some(0));
    assert_eq!(
        settle_answer(&conn, "chat", &ME, &envelope(&latest), false)?,
        Some(("ask".to_owned(), true))
    );
    assert_eq!(own_choice(&conn)?, Some(1));

    // A local optimistic answer cannot erase a newer confirmed sibling vote.
    assert!(answer(
        &conn,
        "chat",
        "ask",
        &ME,
        false,
        &vote("sibling", 4, 0)
    )?);
    assert!(!answer(&conn, "chat", "ask", &ME, false, &first)?);
    assert_eq!(own_choice(&conn)?, Some(0));
    assert!(needing(&conn, &ME, 0, 10, 1, i64::MIN)?.is_empty());
    Ok(())
}

#[test]
fn cancelling_unsent_answers_restores_the_needs_you_item() -> Result<(), StoreError> {
    let conn = room()?;
    let choice = vote("not-posted", 2, 0);
    queue_answer(&conn, "chat", "ask", &ME, &choice)?;
    assert!(needing(&conn, &ME, 0, 10, 1, i64::MIN)?.is_empty());
    assert!(!cancel_pending_for_chat(&conn, "another-chat")?);
    assert!(cancel_pending_for_chat(&conn, "chat")?);
    assert_eq!(own_choice(&conn)?, None);
    let needed = needing(&conn, &ME, 0, 10, 1, i64::MIN)?;
    assert_eq!(
        needed
            .first()
            .map(|row| (row.id.as_str(), row.question.as_str())),
        Some(("ask", "Lunch?")),
    );
    assert_eq!(
        settle_answer(&conn, "chat", &ME, &envelope(&choice), false)?,
        None,
    );
    Ok(())
}

#[test]
fn only_a_confirmed_newest_answer_is_settled() -> Result<(), StoreError> {
    let conn = room()?;
    assert!(!settled_mine(&conn, "chat", "ask", &ME)?);
    // An agent answering under the same bytes is never this person's.
    answer(&conn, "chat", "ask", &ME, true, &vote("agent", 2, 1))?;
    assert!(!settled_mine(&conn, "chat", "ask", &ME)?);
    // Waiting to send, then failed: still not settled.
    let first = vote("first", 3, 0);
    queue_answer(&conn, "chat", "ask", &ME, &first)?;
    assert!(!settled_mine(&conn, "chat", "ask", &ME)?);
    settle_answer(&conn, "chat", &ME, &envelope(&first), false)?;
    assert!(!settled_mine(&conn, "chat", "ask", &ME)?);
    // Confirmed by the chat: settled, and its card repaints so the tally's
    // toggle shows without a reload, with no Needs you change.
    let sent = vote("sent", 4, 0);
    queue_answer(&conn, "chat", "ask", &ME, &sent)?;
    assert_eq!(
        settle_answer(&conn, "chat", &ME, &envelope(&sent), true)?,
        Some(("ask".to_owned(), false))
    );
    assert!(settled_mine(&conn, "chat", "ask", &ME)?);
    // A newer answer waits again; once it is confirmed with the same
    // choice the card still repaints, as it may be minimized again.
    let change = vote("change", 5, 0);
    queue_answer(&conn, "chat", "ask", &ME, &change)?;
    assert!(!settled_mine(&conn, "chat", "ask", &ME)?);
    assert_eq!(
        settle_answer(&conn, "chat", &ME, &envelope(&change), true)?,
        Some(("ask".to_owned(), false))
    );
    assert!(settled_mine(&conn, "chat", "ask", &ME)?);
    Ok(())
}
