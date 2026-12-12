//! An ask's question and options as an agent's card shows them, and its
//! live row when a vote changes whether the tally may be minimized
//! (docs/guidelines/text.md T1, T2; docs/guidelines/app.md F3).

use super::clean;
use crate::text::MAX_TEXT_BYTES;

/// T2: a question's indentation and trailing spaces go before the limit,
/// so they never cost the question its words.
#[test]
fn indentation_uses_none_of_the_question_limit() {
    let options = ["Yes".to_owned(), "No".to_owned()];
    let indented = format!("{}  Lunch at noon?  ", " ".repeat(MAX_TEXT_BYTES));
    assert_eq!(
        clean(&indented, &options).map(|(question, _)| question),
        Some("Lunch at noon?".to_owned())
    );
    let blank = format!("\n{}\t\n", " ".repeat(MAX_TEXT_BYTES));
    assert_eq!(clean(&blank, &options), None);
}

/// A linked device confirming the same choice this device still has
/// pending makes the tally minimizable: the live row says so at once, with
/// no reload (docs/guidelines/app.md F3).
#[test]
fn a_linked_device_confirming_the_same_choice_repaints_the_card()
-> Result<(), crate::store::StoreError> {
    use super::Author;
    use super::answer::{AnswerSource, answer};
    use crate::outcome::{ChatKind, Event};
    use crate::store::{asks as rows, chats, messages};

    const ME: [u8; 32] = [1; 32];
    const PEER: [u8; 32] = [2; 32];
    let store = crate::store::Store::open(std::path::Path::new(":memory:"), &[7; 32])?;
    let conn = store.conn();
    chats::insert(
        conn,
        &chats::NewChat {
            id: "room",
            mls_group_id: &[0],
            group_id: Some("room@cell.test"),
            peer_identity: None,
            name_from_invite: Some("Room"),
            kind: ChatKind::Group,
        },
        1,
    )?;
    let question = messages::insert(
        conn,
        "room",
        messages::Message {
            id: "ask".into(),
            mine: false,
            text: "Picnic or museum?".into(),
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
    .ok_or(crate::store::StoreError::Db)?;
    rows::insert(
        conn,
        "room",
        &question.message,
        &PEER,
        false,
        &["Picnic".into(), "Museum".into()],
    )?;
    let chat = chats::by_id(conn, "room")?.ok_or(crate::store::StoreError::Db)?;
    let vote = |id: &'static str, at: u64| Author {
        key: &ME,
        is_agent: false,
        on_host: false,
        me: &ME,
        id: id.into(),
        at,
    };
    let detail = |events: &[Event]| {
        events.iter().find_map(|event| match event {
            Event::MessagesChanged { messages, .. } => messages
                .iter()
                .find(|message| message.id == "ask")
                .map(|message| message.ask.as_ref().and_then(|ask| ask.detail)),
            _ => None,
        })
    };
    // This device's answer waits to send: nothing to minimize yet.
    let pending = answer(
        conn,
        &chat,
        vote("here", 10),
        "ask",
        1,
        10,
        AnswerSource::Local,
    )?
    .ok_or(crate::store::StoreError::Db)?;
    assert_eq!(detail(&pending), Some(None));
    // The linked device's newer answer, the same choice, arrives confirmed.
    let linked = answer(
        conn,
        &chat,
        vote("linked", 50),
        "ask",
        1,
        50,
        AnswerSource::Received,
    )?
    .ok_or(crate::store::StoreError::Db)?;
    assert_eq!(
        detail(&linked),
        Some(Some(crate::outcome::CardDetail {
            compact: false,
            revision: 0
        }))
    );
    Ok(())
}
