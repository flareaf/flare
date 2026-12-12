//! The private account group is never a human history target, even with a
//! guessed id of a row it holds (ARCHITECTURE.md D5/D12; app.md F3;
//! envelopes.md E2).

use super::{Cell, Registered};
use crate::Core;
use crate::clock::unix_millis;
use crate::codec::new_id;
use crate::outcome::{Anchor, MarkRead, SearchOptions, SearchPage, Window};
use crate::store::StoreError;

async fn read_at(core: &Core, own: &str) -> i64 {
    core.with_session(|s| {
        Ok(s.store
            .conn()
            .query_row(
                "SELECT read_rowid FROM chats WHERE id = ?1 AND kind = 'own'",
                [own],
                |row| row.get::<_, i64>(0),
            )
            .map_err(StoreError::from)?)
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn internal_chat_is_not_a_target() {
    let cell = Cell::start().await;
    let ana = Registered::original(&cell, "Ana", false).await;
    ana.core.ensure_own_group().await.unwrap();
    let own = ana.own_id().await;
    let guessed = new_id();
    let position = ana
        .core
        .with_session(|s| {
            let conn = s.store.conn();
            conn.execute(
                "INSERT INTO messages (chat_id, id, mine, text, at, state)
                     VALUES (?1, ?2, 0, 'internal plan', ?3, 'received')",
                rusqlite::params![own, guessed, unix_millis() as i64],
            )
            .map_err(StoreError::from)?;
            Ok(conn.last_insert_rowid().to_string())
        })
        .await
        .unwrap();
    let before = read_at(&ana.core, &own).await;

    for anchor in [
        Anchor::Latest,
        Anchor::FirstUnread,
        Anchor::Around {
            message_id: guessed.clone(),
        },
        Anchor::After { cursor: "0".into() },
    ] {
        assert_eq!(ana.core.window(&own, anchor, None).await, Window::NotFound);
    }
    assert_eq!(
        ana.core.mark_seen(&own, &guessed, &position).await,
        MarkRead::NotFound
    );
    assert_eq!(read_at(&ana.core, &own).await, before);
    let scoped = SearchOptions {
        chat_id: Some(own.clone()),
        ..SearchOptions::default()
    };
    assert_eq!(
        ana.core.search_page("internal", scoped).await,
        SearchPage::NotFound
    );
    assert!(matches!(
        ana.core.search_page("internal", SearchOptions::default()).await,
        SearchPage::Ok { messages, .. } if messages.is_empty()
    ));
}
