//! Look up an ordered echo's original staged commit (delivery D2, D17).

use rusqlite::{Connection, OptionalExtension as _};

use super::{ENTRY, Entry, StoreError, entry};

pub(crate) fn prepared_commit(
    conn: &Connection,
    chat_id: &str,
) -> Result<Option<Entry>, StoreError> {
    Ok(conn
        .prepare_cached(&format!(
            "{ENTRY} WHERE chat_id = ?1 AND kind = 'commit' AND failed = 0 AND body IS NOT NULL
         AND NOT EXISTS (SELECT 1 FROM outbox_trees t WHERE t.seq = outbox.seq)
         ORDER BY seq LIMIT 1",
        ))?
        .query_row([chat_id], entry)
        .optional()?)
}
