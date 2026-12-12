//! Card visibility, authenticated issuers and revocation across chat deletion
//! (docs/guidelines/envelopes.md E2–E3; docs/guidelines/keys.md K3).

use super::{get, insert, minted_insert, minted_live, minted_remove, view};
use crate::store::{
    StoreError, chats,
    history::rows::tests::{AUTHOR, live, store},
    messages::State,
};

#[test]
fn only_a_visible_received_card_with_a_token_can_start_a_chat() -> Result<(), StoreError> {
    let conn = store()?;
    let received = live(&conn, "local", 1, 1, State::Received)?.message.id;
    let bare = live(&conn, "local", 2, 1, State::Received)?.message.id;
    let mine = live(&conn, "local", 3, 1, State::Sent)?.message.id;
    insert(&conn, "local", &received, "Peer", Some("peer-token"))?;
    insert(&conn, "local", &bare, "Peer", None)?;
    insert(&conn, "local", &mine, "Me", Some("my-token"))?;

    let card = get(&conn, "local", &received, 99)?.ok_or(StoreError::Db)?;
    assert_eq!(card.issuer, Some(AUTHOR));
    assert_eq!(card.token.as_deref(), Some("peer-token"));
    let projection = view(&conn, "local", &received, 99)?.ok_or(StoreError::Db)?;
    let bare_projection = view(&conn, "local", &bare, 99)?.ok_or(StoreError::Db)?;
    let mine_projection = view(&conn, "local", &mine, 99)?.ok_or(StoreError::Db)?;
    let mine_card = get(&conn, "local", &mine, 99)?.ok_or(StoreError::Db)?;
    assert!(projection.can_start);
    assert!(!bare_projection.can_start);
    assert!(!mine_projection.can_start);
    assert!(mine_card.issuer.is_none());

    conn.execute(
        "UPDATE messages SET expires_at = 100 WHERE chat_id = 'local' AND id = ?1",
        [&received],
    )?;
    assert!(get(&conn, "local", &received, 99)?.is_some());
    assert!(get(&conn, "local", &received, 100)?.is_none());
    assert!(view(&conn, "local", &received, 100)?.is_none());

    conn.execute(
        "UPDATE messages SET retracted = 1 WHERE chat_id = 'local' AND id = ?1",
        [&received],
    )?;
    assert!(get(&conn, "local", &received, 99)?.is_none());
    assert!(view(&conn, "local", &received, 99)?.is_none());

    conn.execute(
        "UPDATE chats SET state = 'superseded' WHERE id = 'local'",
        [],
    )?;
    assert!(get(&conn, "local", &bare, 99)?.is_none());
    assert!(view(&conn, "local", &bare, 99)?.is_none());
    Ok(())
}

#[test]
fn deleting_a_chat_erases_cards_but_leaves_live_selectors_revocable() -> Result<(), StoreError> {
    let conn = store()?;
    let received = live(&conn, "local", 1, 1, State::Received)?.message.id;
    insert(&conn, "local", &received, "Peer", Some("peer-token"))?;
    minted_insert(&conn, "live", "local", 100)?;
    minted_insert(&conn, "expired", "local", 99)?;

    chats::delete(&conn, "local")?;
    let cards: u32 = conn.query_row("SELECT count(*) FROM cards", [], |row| row.get(0))?;
    assert_eq!(cards, 0);
    assert_eq!(minted_live(&conn, 99)?, ["live"]);
    minted_remove(&conn, "live")?;
    assert!(minted_live(&conn, 99)?.is_empty());
    Ok(())
}
