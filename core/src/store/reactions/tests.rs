//! SQLite reaction order and aggregation (ARCHITECTURE.md D10;
//! docs/guidelines/envelopes.md E2).

use super::*;
use crate::store::{
    history::rows::tests::{OTHER_GROUP, chat, live, store},
    messages::State,
};

const ME: [u8; 32] = [1; 32];
const PEER: [u8; 32] = [2; 32];

#[test]
fn a_removal_survives_late_adds_and_same_stamp_replays() -> Result<(), StoreError> {
    for remove_arrives_first in [false, true] {
        let conn = store()?;
        let id = live(&conn, "local", 1, 1, State::Received)?.message.id;
        let update = |emoji, at, event| set(&conn, "local", &id, &ME, emoji, at, event);
        if !remove_arrives_first {
            assert!(update(Some("👍"), 10, "a")?);
        }
        assert!(update(None, 10, "b")?);
        assert!(!update(Some("👍"), 10, "a")?);
        assert!(!update(Some("❤️"), 9, "z")?);
        assert!(!update(None, 10, "b")?);
        assert_eq!(last_at(&conn, "local", &id, &ME)?, Some(10));
        assert!(counts(&conn, "local", &[&id], &ME)?.is_empty());
        assert!(update(Some("❤️"), 11, "a")?);
        assert_eq!(counts(&conn, "local", &[&id], &ME)?[&id][0].emoji, "❤️");
    }
    Ok(())
}

#[test]
fn reactions_group_by_emoji_once_per_member_and_stay_with_their_chat() -> Result<(), StoreError> {
    let conn = store()?;
    chat(&conn, "other", Some(OTHER_GROUP), "group", "active")?;
    let id = live(&conn, "local", 1, 1, State::Received)?.message.id;
    let second = live(&conn, "local", 2, 1, State::Received)?.message.id;
    live(&conn, "other", 1, 1, State::Received)?;
    set(&conn, "local", &id, &ME, Some("😮"), 10, "a")?;
    set(&conn, "local", &id, &ME, Some("❤️"), 10, "b")?;
    set(&conn, "local", &id, &PEER, Some("❤️"), 11, "c")?;
    set(&conn, "local", &id, &[3; 32], Some("👍"), 9, "d")?;
    set(&conn, "local", &second, &ME, Some("😢"), 10, "e")?;
    set(&conn, "other", &id, &ME, Some("😂"), 10, "f")?;

    let page = counts(&conn, "local", &[&id, &second, &id], &ME)?;
    assert_eq!(
        page[&id],
        [
            Count {
                emoji: "👍".into(),
                count: 1,
                mine: false
            },
            Count {
                emoji: "❤️".into(),
                count: 2,
                mine: true
            },
        ],
    );
    assert_eq!(
        page[&second],
        [Count {
            emoji: "😢".into(),
            count: 1,
            mine: true
        }]
    );
    let page = counts(&conn, "local", &[&second], &PEER)?;
    assert!(!page.contains_key(&id));
    assert!(!page[&second][0].mine);
    Ok(())
}

#[test]
fn actor_pages_follow_reaction_order_and_any_change_moves_the_version() -> Result<(), StoreError> {
    let conn = store()?;
    let id = live(&conn, "local", 1, 1, State::Received)?.message.id;
    set(&conn, "local", &id, &[3; 32], Some("👍"), 12, "c")?;
    // The same stamp and envelope id still order by member.
    set(&conn, "local", &id, &PEER, Some("👍"), 10, "a")?;
    set(&conn, "local", &id, &ME, Some("👍"), 10, "a")?;
    set(&conn, "local", &id, &[4; 32], Some("❤️"), 11, "d")?;
    set(&conn, "local", &id, &[5; 32], Some("👍"), 13, "e")?;
    set(&conn, "local", &id, &[5; 32], None, 14, "f")?;

    assert_eq!(
        actors(&conn, "local", &id, "👍", 0, 2)?,
        (vec![ME, PEER], true)
    );
    assert_eq!(
        actors(&conn, "local", &id, "👍", 2, 2)?,
        (vec![[3; 32]], false)
    );
    assert!(actors(&conn, "local", &id, "😮", 0, 2)?.0.is_empty());

    let before = version(&conn, "local", &id)?;
    assert_eq!(version(&conn, "local", &id)?, before);
    set(&conn, "local", &id, &ME, None, 15, "g")?;
    let removed = version(&conn, "local", &id)?;
    assert_ne!(removed, before);
    set(&conn, "local", &id, &ME, Some("👍"), 16, "h")?;
    assert_ne!(version(&conn, "local", &id)?, removed);
    Ok(())
}
