//! Upgrading the encrypted timeline from host-only text metadata
//! (docs/guidelines/envelopes.md E2; ARCHITECTURE.md §6).

use super::{Connection, MIGRATIONS, StoreError, migrate};
use crate::store::{host_activity, messages};

#[test]
fn host_mentions_and_replies_survive_the_timeline_upgrade() -> Result<(), StoreError> {
    let mut conn = Connection::open_in_memory()?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    let version = MIGRATIONS
        .iter()
        .position(|sql| *sql == host_activity::TIMELINE_MIGRATION)
        .ok_or(StoreError::Db)?;
    for migration in &MIGRATIONS[..version] {
        conn.execute_batch(migration)?;
    }
    conn.pragma_update(None, "user_version", version as i64)?;
    conn.execute_batch(
        "INSERT INTO chats (id, mls_group_id, created_at, updated_at) VALUES
             ('a', x'01', 0, 0), ('b', x'02', 0, 0);
         INSERT INTO messages (rowid, chat_id, id, mine, text, at, state, reply_to, retracted)
         VALUES (1, 'a', 'same', 0, '', 1, 'received', NULL, 1),
                (2, 'a', 'reply', 0, 'second', 2, 'received', 'canonical', 0),
                (3, 'b', 'same', 0, 'third', 3, 'received', NULL, 0);
         INSERT INTO host_text_meta (chat_id, message_id, reply_to, mentions_me) VALUES
                ('a', 'same', 'legacy', 1), ('a', 'reply', 'other', 0);",
    )?;
    migrate(&mut conn)?;
    let (page, _) = messages::page(&conn, "a", None, 10)?;
    let legacy = &page[0];
    assert_eq!(legacy.rowid, 1);
    assert!(legacy.message.mentions_me && legacy.message.retracted);
    assert!(legacy.message.text.is_empty());
    assert_eq!(legacy.message.reply_to.as_deref(), Some("legacy"));
    assert_eq!(page[1].message.reply_to.as_deref(), Some("canonical"));
    assert!(!page[1].message.mentions_me);
    let other = messages::get(&conn, "b", "same")?.ok_or(StoreError::Db)?;
    assert!(!other.message.mentions_me);
    assert!(other.message.reply_to.is_none());
    Ok(())
}
