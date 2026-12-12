//! A stored hide is bound to the message revision it was chosen at and
//! leaves with that revision: a winning edit or a retraction clears it, a
//! losing edit keeps it (docs/guidelines/app.md F3; envelopes.md E2).

use super::*;
use crate::store::edits::{apply, retract};
use crate::store::history::rows::tests::{live, store};
use crate::store::messages::State;

/// How many choices are stored for message `id`, of any kind.
fn stored(conn: &Connection, id: &str) -> Result<i64, StoreError> {
    Ok(conn.query_row(
        "SELECT count(*) FROM card_display WHERE message_id = ?1",
        [id],
        |row| row.get(0),
    )?)
}

fn shown(conn: &Connection, id: &str) -> Result<Option<CardDetail>, StoreError> {
    detail(conn, "local", id, CardKind::Web)
}

#[test]
fn a_hide_follows_its_revision() -> Result<(), StoreError> {
    let conn = store()?;
    let id = live(&conn, "local", 1, 1, State::Received)?.message.id;
    set(&conn, "local", &id, CardKind::Web, 0, true)?;
    assert_eq!(
        shown(&conn, &id)?,
        Some(CardDetail {
            compact: true,
            revision: 0
        })
    );
    // Another kind on the same message is its own choice.
    assert_eq!(
        detail(&conn, "local", &id, CardKind::Contact)?.map(|d| d.compact),
        Some(false)
    );

    // A winning edit deletes it at once; the edit's stamp is the new
    // revision.
    assert!(apply(&conn, "local", &id, "newer", None, 5, "e")?);
    assert_eq!(stored(&conn, &id)?, 0);
    assert_eq!(
        shown(&conn, &id)?,
        Some(CardDetail {
            compact: false,
            revision: 5
        })
    );
    // Bound to a nonzero revision: an older revision's row never counts.
    set(&conn, "local", &id, CardKind::Web, 0, true)?;
    assert_eq!(shown(&conn, &id)?.map(|d| d.compact), Some(false));
    set(&conn, "local", &id, CardKind::Web, 5, true)?;
    assert_eq!(shown(&conn, &id)?.map(|d| d.compact), Some(true));

    // A losing edit keeps it.
    assert!(!apply(&conn, "local", &id, "older", None, 4, "d")?);
    assert_eq!(shown(&conn, &id)?.map(|d| d.compact), Some(true));
    // A winning edit at the same stamp, by a later edit id, keeps the
    // revision and still deletes the choice: a row is never reread as new.
    assert!(apply(&conn, "local", &id, "same time", None, 5, "f")?);
    assert_eq!(stored(&conn, &id)?, 0);
    set(&conn, "local", &id, CardKind::Web, 5, true)?;

    // A retraction clears it, though the row stays as a tombstone.
    assert!(retract(&conn, "local", &id)?);
    assert_eq!(stored(&conn, &id)?, 0);
    Ok(())
}
