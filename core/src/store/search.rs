//! The device-local FTS index over the encrypted timeline (ARCHITECTURE.md §1;
//! docs/guidelines/envelopes.md E2; wireframe 9.7).

use rusqlite::Connection;

use super::StoreError;

pub(super) const MIGRATION: &str = "
    CREATE VIRTUAL TABLE messages_fts USING fts5(
        text, content = 'messages', content_rowid = 'rowid',
        tokenize = 'unicode61 remove_diacritics 2'
    );
    INSERT INTO messages_fts (messages_fts, rank) VALUES ('secure-delete', 1);

    CREATE TRIGGER messages_fts_insert AFTER INSERT ON messages
    WHEN new.system IS NULL AND new.retracted = 0 AND new.text != '' BEGIN
        INSERT INTO messages_fts (rowid, text) VALUES (new.rowid, new.text);
    END;
    CREATE TRIGGER messages_fts_delete AFTER DELETE ON messages
    WHEN old.system IS NULL AND old.retracted = 0 AND old.text != '' BEGIN
        INSERT INTO messages_fts (messages_fts, rowid, text) VALUES ('delete', old.rowid, old.text);
    END;
    CREATE TRIGGER messages_fts_update AFTER UPDATE OF rowid, text, retracted, system ON messages
    WHEN old.rowid != new.rowid OR old.text != new.text OR old.retracted != new.retracted
         OR old.system IS NOT new.system BEGIN
        INSERT INTO messages_fts (messages_fts, rowid, text) SELECT 'delete', old.rowid, old.text
        WHERE old.system IS NULL AND old.retracted = 0 AND old.text != '';
        INSERT INTO messages_fts (rowid, text) SELECT new.rowid, new.text
        WHERE new.system IS NULL AND new.retracted = 0 AND new.text != '';
    END;
    INSERT INTO messages_fts (rowid, text) SELECT rowid, text FROM messages
    WHERE system IS NULL AND retracted = 0 AND text != '';";

/// Compact after a committed erasure. The triggers already removed the hits.
pub(crate) fn optimize(conn: &Connection) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO messages_fts (messages_fts) VALUES ('optimize')",
        [],
    )?;
    Ok(())
}
