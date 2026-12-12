//! A continuation names one position in one reaction list as it stood
//! (ARCHITECTURE.md D10; docs/guidelines/app.md F3, F6).

use super::*;
use crate::store::StoreError;
use crate::store::history::rows::tests::{live, store};
use crate::store::messages::State;

const ME: [u8; 32] = [1; 32];
const PEER: [u8; 32] = [2; 32];
const CY: [u8; 32] = [3; 32];

#[test]
fn a_change_between_pages_restarts_rather_than_repeating_a_member() -> Result<(), StoreError> {
    let conn = store()?;
    let id = live(&conn, "local", 1, 1, State::Received)?.message.id;
    reactions::set(&conn, "local", &id, &ME, Some("👍"), 10, "a")?;
    reactions::set(&conn, "local", &id, &PEER, Some("👍"), 11, "b")?;
    reactions::set(&conn, "local", &id, &CY, Some("👍"), 12, "c")?;
    let Some((first, Some(next))) = actor_rows(&conn, "local", &id, "👍", None, 2)? else {
        return Err(StoreError::Db);
    };
    assert_eq!(first, [ME, PEER]);
    assert_eq!(
        actor_rows(&conn, "local", &id, "👍", Some(&next), 2)?,
        Some((vec![CY], None))
    );

    // Me, already listed, take my reaction back and add it again: it is now
    // the newest, past the cursor, so the old continuation must not serve.
    reactions::set(&conn, "local", &id, &ME, None, 13, "d")?;
    reactions::set(&conn, "local", &id, &ME, Some("👍"), 14, "e")?;
    assert_eq!(actor_rows(&conn, "local", &id, "👍", Some(&next), 2)?, None);
    let Some((again, Some(more))) = actor_rows(&conn, "local", &id, "👍", None, 2)? else {
        return Err(StoreError::Db);
    };
    assert_eq!(again, [PEER, CY]);
    assert_eq!(
        actor_rows(&conn, "local", &id, "👍", Some(&more), 2)?,
        Some((vec![ME], None))
    );
    Ok(())
}

#[test]
fn a_cursor_serves_only_the_list_it_was_issued_for() -> Result<(), StoreError> {
    let conn = store()?;
    let id = live(&conn, "local", 1, 1, State::Received)?.message.id;
    let other = live(&conn, "local", 2, 1, State::Received)?.message.id;
    for target in [&id, &other] {
        reactions::set(&conn, "local", target, &ME, Some("👍"), 10, "a")?;
        reactions::set(&conn, "local", target, &PEER, Some("👍"), 11, "b")?;
    }
    reactions::set(&conn, "local", &id, &CY, Some("❤️"), 12, "c")?;
    let Some((_, Some(next))) = actor_rows(&conn, "local", &id, "👍", None, 1)? else {
        return Err(StoreError::Db);
    };
    let (offset, tag) = next.split_once('.').ok_or(StoreError::Db)?;
    for (target, emoji, cursor) in [
        (other.as_str(), "👍", next.clone()),
        (id.as_str(), "❤️", next.clone()),
        (id.as_str(), "👍", format!("0.{tag}")),
        (
            id.as_str(),
            "👍",
            format!("{offset}.AAAAAAAAAAAAAAAAAAAAAA"),
        ),
        (id.as_str(), "👍", offset.to_owned()),
    ] {
        assert_eq!(
            actor_rows(&conn, "local", target, emoji, Some(&cursor), 1)?,
            None,
            "{cursor} for {emoji}"
        );
    }
    assert_eq!(
        actor_rows(&conn, "local", &id, "👍", Some(&next), 1)?,
        Some((vec![PEER], None))
    );
    Ok(())
}

#[test]
fn a_cursor_no_page_could_issue_is_refused_even_with_its_tag() -> Result<(), StoreError> {
    let conn = store()?;
    // No reactions: the fingerprint is predictable, so its tag can be made.
    let bare = live(&conn, "local", 1, 1, State::Received)?.message.id;
    let empty = reactions::version(&conn, "local", &bare)?;
    for offset in [0, 2, 50] {
        let forged = continuation("local", &bare, "👍", &empty, offset);
        assert_eq!(
            actor_rows(&conn, "local", &bare, "👍", Some(&forged), 2)?,
            None,
            "{forged}"
        );
    }

    // Two reactors on a page of two: no position past them was ever issued.
    let id = live(&conn, "local", 2, 1, State::Received)?.message.id;
    reactions::set(&conn, "local", &id, &ME, Some("👍"), 10, "a")?;
    reactions::set(&conn, "local", &id, &PEER, Some("👍"), 11, "b")?;
    let version = reactions::version(&conn, "local", &id)?;
    for offset in [1, 2, 4] {
        let forged = continuation("local", &id, "👍", &version, offset);
        assert_eq!(
            actor_rows(&conn, "local", &id, "👍", Some(&forged), 2)?,
            None,
            "{forged}"
        );
    }
    Ok(())
}
