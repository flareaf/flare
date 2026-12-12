//! Draft revisions, spending and the list marker in an encrypted store
//! (docs/guidelines/envelopes.md E1–E3; app.md F3).

use std::path::Path;

use super::*;
use crate::store::{Store, chats};

const MARKER: &str = "unsent-draft-marker";

fn store() -> Result<Store, StoreError> {
    let store = Store::open(Path::new(":memory:"), &[7; 32])?;
    store.conn().execute_batch(
        "INSERT INTO account(id, name, cell_host, created_at) VALUES (1, 'Ana', 'example.test', 1);
         INSERT INTO chats(id, group_id, mls_group_id, created_at, updated_at, kind)
             VALUES ('older', 'older@example.test', x'01', 1, 1, 'group'),
                    ('newer', 'newer@example.test', x'02', 1, 1, 'group');
         INSERT INTO messages(rowid, chat_id, id, mine, text, at, state) VALUES
             (1, 'older', 'm-1', 0, 'first', 100, 'received'),
             (2, 'newer', 'm-2', 0, 'second', 200, 'received');",
    )?;
    Ok(store)
}

fn words(source: &str) -> Fields<'_> {
    Fields {
        source,
        text_format: Some(1),
        mentions: &[],
        reply_to: Some("m-1"),
    }
}

#[test]
fn every_write_takes_a_new_revision_and_a_stale_one_loses() -> Result<(), StoreError> {
    let db = store()?;
    let conn = db.conn();
    let first = store_draft(conn, "older", 0, Some(&words("hello")))?;
    assert_eq!(
        first,
        Write::Stored {
            revision: 1,
            flipped: true
        }
    );
    // A second writer that also started from nothing loses, and learns 1.
    assert_eq!(
        store_draft(conn, "older", 0, Some(&words("other")))?,
        Write::Conflict(1)
    );
    // Clearing is a write too: the tombstone has its own revision.
    assert_eq!(
        store_draft(conn, "older", 1, None)?,
        Write::Stored {
            revision: 2,
            flipped: true
        }
    );
    let cleared = get(conn, "older")?.ok_or(StoreError::Db)?;
    assert!(!cleared.live && cleared.source.is_empty() && cleared.reply_to.is_none());
    assert_eq!(cleared.revision, 2);
    // A writer still holding 1 cannot bring the cleared words back.
    assert_eq!(
        store_draft(conn, "older", 1, Some(&words("hello")))?,
        Write::Conflict(2)
    );
    // Another chat's draft is its own, and the clock never repeats.
    assert_eq!(
        store_draft(conn, "newer", 0, Some(&words("elsewhere")))?,
        Write::Stored {
            revision: 3,
            flipped: true
        }
    );
    assert_eq!(get(conn, "older")?.map(|saved| saved.revision), Some(2));
    Ok(())
}

#[test]
fn a_chat_made_again_never_reuses_an_old_revision() -> Result<(), StoreError> {
    let db = store()?;
    let conn = db.conn();
    store_draft(conn, "older", 0, Some(&words("before")))?;
    store_draft(conn, "older", 1, Some(&words("again")))?;
    conn.execute("DELETE FROM messages WHERE chat_id = 'older'", [])?;
    chats::delete(conn, "older")?;
    assert!(get(conn, "older")?.is_none());
    conn.execute(
        "INSERT INTO chats(id, group_id, mls_group_id, created_at, updated_at, kind)
         VALUES ('older', 'older@example.test', x'01', 1, 1, 'group')",
        [],
    )?;
    // A handle from before the chat went away (revision 1 or 2) never
    // matches what a new draft is given.
    assert_eq!(
        store_draft(conn, "older", 0, Some(&words("after")))?,
        Write::Stored {
            revision: 3,
            flipped: true
        }
    );
    assert_eq!(store_draft(conn, "older", 1, None)?, Write::Conflict(3));
    Ok(())
}

#[test]
fn a_commit_spends_only_the_live_current_revision() -> Result<(), StoreError> {
    let db = store()?;
    let conn = db.conn();
    store_draft(conn, "older", 0, Some(&words("send me")))?;
    store_draft(conn, "older", 1, Some(&words("send me now")))?;
    assert_eq!(consume(conn, "older", 1, "queued")?, None);
    assert_eq!(consume(conn, "older", 2, "queued")?, Some(4));
    let spent = get(conn, "older")?.ok_or(StoreError::Db)?;
    assert!(!spent.live && spent.source.is_empty() && spent.text_format.is_none());
    assert_eq!(
        spent.consumed,
        Some(Spent {
            revision: 2,
            message: "queued".to_owned(),
            cleared: 4
        })
    );
    // A cleared draft has nothing to spend; a later write keeps the record.
    assert_eq!(consume(conn, "older", 4, "again")?, None);
    store_draft(conn, "older", 4, Some(&words("next")))?;
    let next = get(conn, "older")?.ok_or(StoreError::Db)?;
    assert_eq!(
        next.consumed,
        Some(Spent {
            revision: 2,
            message: "queued".to_owned(),
            cleared: 4
        })
    );
    assert_eq!(next.mentions, Vec::new());
    Ok(())
}

#[test]
fn the_list_marks_a_draft_without_moving_or_counting_it() -> Result<(), StoreError> {
    let db = store()?;
    let conn = db.conn();
    let listed = |conn: &Connection| -> Result<Vec<(String, u32, bool)>, StoreError> {
        Ok(chats::list(conn)?
            .into_iter()
            .map(|chat| (chat.id, chat.unread, chat.has_draft))
            .collect())
    };
    let before = listed(conn)?;
    assert_eq!(
        before,
        [("newer".into(), 1, false), ("older".into(), 1, false)]
    );
    store_draft(conn, "older", 0, Some(&words(MARKER)))?;
    assert_eq!(
        listed(conn)?,
        [("newer".into(), 1, false), ("older".into(), 1, true)]
    );
    store_draft(conn, "older", 1, None)?;
    assert_eq!(listed(conn)?, before);
    Ok(())
}

fn store_draft(
    conn: &Connection,
    chat_id: &str,
    expected: u64,
    fields: Option<&Fields<'_>>,
) -> Result<Write, StoreError> {
    super::store(conn, chat_id, expected, fields)
}
