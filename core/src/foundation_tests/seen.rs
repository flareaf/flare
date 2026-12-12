//! An observed row is marked only where it was observed, and any stored id
//! on the unread frontier can be reached and marked (ARCHITECTURE.md D10;
//! docs/guidelines/app.md F3; envelopes.md E2).

use super::{Cell, Registered, direct};
use crate::Core;
use crate::clock::unix_millis;
use crate::codec::new_id;
use crate::outcome::{Anchor, MarkRead, Message, Window};
use crate::store::messages::{self, State};
use crate::store::{StoreError, chats};

async fn person_chat() -> (Cell, Registered, String, [u8; 32]) {
    let cell = Cell::start().await;
    let ana = Registered::original(&cell, "Ana", false).await;
    let ben = Registered::original(&cell, "Ben", false).await;
    let (_, chat) = direct(&ana, &ben, None, false).await;
    (cell, ana, chat, ben.identity)
}

/// Delivers a received row from `sender`: live, or at an archive position.
async fn received(core: &Core, chat: &str, id: &str, sender: [u8; 32], archived: Option<i64>) {
    let (chat, id) = (chat.to_owned(), id.to_owned());
    core.with_session(move |s| {
        s.save(|tx| {
            if let Some(rowid) = archived {
                tx.execute(
                    "INSERT INTO messages (rowid, chat_id, id, mine, text, at, state, sender)
                     VALUES (?1, ?2, ?3, 0, ?3, 1, 'received', ?4)",
                    rusqlite::params![rowid, chat, id, sender.as_slice()],
                )?;
                return Ok(());
            }
            let row = messages::Message {
                id: id.clone(),
                mine: false,
                text: id.clone(),
                at: unix_millis(),
                state: State::Received,
                system: None,
                sender: Some(sender),
                reply_to: None,
                forwarded: false,
                mentions_me: false,
                edited_at: None,
                edit_event: None,
                retracted: false,
                expires_at: None,
            };
            messages::insert(tx, &chat, row)?.ok_or(StoreError::Db)?;
            Ok(())
        })
    })
    .await
    .unwrap();
}

/// (unread, queued sends) for the chat.
async fn state(core: &Core, chat: &str) -> (u32, i64) {
    let chat = chat.to_owned();
    core.with_session(move |s| {
        let conn = s.store.conn();
        let unread = chats::by_id(conn, &chat)?.unwrap().unread;
        let queued = conn
            .query_row(
                "SELECT count(*) FROM outbox WHERE chat_id = ?1",
                [&chat],
                |row| row.get(0),
            )
            .map_err(StoreError::from)?;
        Ok((unread, queued))
    })
    .await
    .unwrap()
}

async fn shown(core: &Core, chat: &str, anchor: Anchor) -> (Vec<Message>, Option<String>) {
    match core.window(chat, anchor, None).await {
        Window::Ok {
            messages,
            first_unread_id,
            ..
        } => (messages, first_unread_id),
        other => panic!("no window: {other:?}"),
    }
}

fn cursor_of(messages: &[Message], id: &str) -> String {
    messages.iter().find(|m| m.id == id).unwrap().cursor.clone()
}

#[tokio::test]
async fn a_promoted_archive_row_is_not_the_row_seen() {
    let (_cell, ana, chat, ben) = person_chat().await;
    let (a, b) = (new_id(), new_id());
    received(&ana.core, &chat, &a, ben, Some(-1)).await;
    let observed = cursor_of(&shown(&ana.core, &chat, Anchor::Latest).await.0, &a);
    // B arrives, then A's live copy promotes it past B before the mark lands.
    received(&ana.core, &chat, &b, ben, None).await;
    received(&ana.core, &chat, &a, ben, None).await;
    let before = state(&ana.core, &chat).await;
    assert_eq!(before.0, 2);
    assert_eq!(
        ana.core.mark_seen(&chat, &a, &observed).await,
        MarkRead::NotFound
    );
    assert_eq!(state(&ana.core, &chat).await, before);
    let (rows, first) = shown(&ana.core, &chat, Anchor::Latest).await;
    assert_eq!(first.as_deref(), Some(b.as_str()));
    // Observed again where it now is, A covers B and sends one receipt.
    let moved = cursor_of(&rows, &a);
    assert_ne!(moved, observed);
    assert_eq!(ana.core.mark_seen(&chat, &a, &moved).await, MarkRead::Ok);
    assert_eq!(state(&ana.core, &chat).await, (0, before.1 + 1));
}

#[tokio::test]
async fn an_odd_stored_id_on_the_frontier_can_be_marked() {
    let (_cell, ana, chat, ben) = person_chat().await;
    // The receive path stores a sender's envelope id as given.
    let odd = "not a canonical id ✓";
    received(&ana.core, &chat, odd, ben, None).await;
    assert_eq!(state(&ana.core, &chat).await.0, 1);
    let (_, first) = shown(&ana.core, &chat, Anchor::FirstUnread).await;
    assert_eq!(first.as_deref(), Some(odd));
    let around = Anchor::Around {
        message_id: odd.into(),
    };
    let (rows, _) = shown(&ana.core, &chat, around).await;
    let cursor = cursor_of(&rows, odd);
    assert_eq!(ana.core.mark_seen(&chat, odd, &cursor).await, MarkRead::Ok);
    assert_eq!(state(&ana.core, &chat).await.0, 0);
    let (_, first) = shown(&ana.core, &chat, Anchor::FirstUnread).await;
    assert_eq!(first, None);
}

/// The marker is the store's: a fresh session over the same store opens on
/// the first row never marked, and on nothing once every row was.
#[tokio::test]
async fn the_read_position_survives_a_relaunch() {
    let (_cell, ana, chat, ben) = person_chat().await;
    let (a, b, c) = (new_id(), new_id(), new_id());
    for id in [&a, &b, &c] {
        received(&ana.core, &chat, id, ben, None).await;
    }
    let (rows, _) = shown(&ana.core, &chat, Anchor::Latest).await;
    let through_b = cursor_of(&rows, &b);
    assert_eq!(
        ana.core.mark_seen(&chat, &b, &through_b).await,
        MarkRead::Ok
    );
    drop(ana.core);

    let (relaunched, _) = ana.install.open();
    let (rows, first) = shown(&relaunched, &chat, Anchor::Latest).await;
    assert_eq!(first.as_deref(), Some(c.as_str()));
    assert_eq!(state(&relaunched, &chat).await.0, 1);
    let through_c = cursor_of(&rows, &c);
    assert_eq!(
        relaunched.mark_seen(&chat, &c, &through_c).await,
        MarkRead::Ok
    );
    drop(relaunched);

    let (again, _) = ana.install.open();
    assert_eq!(shown(&again, &chat, Anchor::Latest).await.1, None);
    assert_eq!(state(&again, &chat).await.0, 0);
}
