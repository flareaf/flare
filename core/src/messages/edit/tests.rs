//! Exact Q2 edit window and authenticated authorship (ARCHITECTURE.md D10; E4).

use super::{EDIT_FOR_MS, accept, in_window};
use crate::store::messages::{Message, State, Stored};

#[test]
fn an_edit_after_a_day_is_refused() {
    let at = 10_000;
    assert!(in_window(at, at));
    assert!(in_window(at, at + EDIT_FOR_MS));
    assert!(!in_window(at, at + EDIT_FOR_MS + 1));
    assert!(!in_window(at, at - 1));
}

#[test]
fn an_edit_from_someone_else_is_ignored() {
    let me = [2; 32];
    let author = [3; 32];
    let foreign = [4; 32];
    let at = 100;
    let mut row = Stored {
        rowid: 1,
        has_attachments: false,
        has_card: false,
        text_format: None,
        text_version: 0,
        message: Message {
            id: "original".into(),
            mine: false,
            text: "Original message".into(),
            at,
            state: State::Received,
            system: None,
            sender: Some(author),
            reply_to: None,
            forwarded: false,
            edited_at: None,
            edit_event: None,
            retracted: false,
            expires_at: None,
            mentions_me: false,
        },
    };
    assert!(accept(&row, &me, &author, at + 1));
    assert!(!accept(&row, &me, &foreign, at + 1));
    row.message.sender = None;
    assert!(!accept(&row, &me, &me, at + 1));
    row.message.mine = true;
    assert!(!accept(&row, &me, &author, at + 1));
    assert!(accept(&row, &me, &me, at + 1));
}
