//! The ciphertext of an agent file moves out of SQLCipher into a staged file,
//! once, and a draft may be as large as any cell stores (ARCHITECTURE.md §6;
//! docs/guidelines/envelopes.md E2; delivery.md D11–D13).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension};

use super::staged;
use crate::store::StoreError;

/// A draft already announced to its sponsor is `held`, an approved or
/// direct one `target`; none of them has a review copy. The trigger goes
/// with the old table and is made again; a review reservation is cancelled
/// as the conversation's is.
pub(crate) const REBUILD_MIGRATION: &str = "CREATE TABLE host_files_next (
    send_id TEXT PRIMARY KEY,
    chat_id TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    room BLOB NOT NULL,
    group_id TEXT NOT NULL,
    agent_key BLOB NOT NULL CHECK (length(agent_key) = 32),
    floor INTEGER NOT NULL,
    ready INTEGER NOT NULL CHECK (ready IN (0, 1)),
    check_at INTEGER NOT NULL DEFAULT 0,
    not_before INTEGER NOT NULL DEFAULT 0 CHECK (not_before >= 0),
    preview TEXT NOT NULL,
    plain_len INTEGER NOT NULL CHECK (plain_len BETWEEN 0 AND 104857600),
    key BLOB NOT NULL CHECK (length(key) = 32),
    digest BLOB NOT NULL CHECK (length(digest) = 32),
    sealed BLOB,
    upload_id TEXT,
    blob_id TEXT,
    phase TEXT NOT NULL CHECK (phase IN ('review', 'held', 'target')),
    review_upload_id TEXT,
    review_blob_id TEXT,
    text_format INTEGER CHECK (text_format BETWEEN 0 AND 255),
    document TEXT,
    CHECK ((upload_id IS NULL) = (blob_id IS NULL)),
    CHECK ((review_upload_id IS NULL) = (review_blob_id IS NULL)),
    CHECK (ready OR upload_id IS NULL),
    CHECK ((phase = 'target') = ready),
    CHECK (phase = 'review' OR review_upload_id IS NULL)
) STRICT;
INSERT INTO host_files_next (send_id, chat_id, room, group_id, agent_key, floor, ready,
    check_at, not_before, preview, plain_len, key, digest, sealed, upload_id, blob_id, phase)
SELECT send_id, chat_id, room, group_id, agent_key, floor, ready, check_at, not_before,
    preview, plain_len, key, digest, sealed, upload_id, blob_id,
    CASE WHEN ready THEN 'target' ELSE 'held' END
FROM host_files;
DROP TABLE host_files;
ALTER TABLE host_files_next RENAME TO host_files;
CREATE INDEX host_files_due ON host_files(check_at);
CREATE TRIGGER host_files_cancel AFTER DELETE ON host_files WHEN OLD.upload_id IS NOT NULL
BEGIN
    INSERT OR IGNORE INTO host_file_cancels (upload_id) VALUES (OLD.upload_id);
END;
CREATE TRIGGER host_files_cancel_review AFTER DELETE ON host_files
WHEN OLD.review_upload_id IS NOT NULL
BEGIN
    INSERT OR IGNORE INTO host_file_cancels (upload_id) VALUES (OLD.review_upload_id);
END;";

/// Write each draft's ciphertext kept inline by an older release to its
/// staged file, then forget the column: one row at a time, so no more than
/// one legacy ciphertext is ever in memory. A file that cannot be written
/// yet stays inline for the next turn, and is not sent until it moves.
pub(crate) fn upgrade_inline(conn: &Connection, dir: &Path) -> Result<(), StoreError> {
    let mut after = 0_i64;
    loop {
        let next = conn
            .prepare_cached(
                "SELECT rowid, send_id, sealed FROM host_files
                 WHERE sealed IS NOT NULL AND rowid > ?1 ORDER BY rowid LIMIT 1",
            )?
            .query_row([after], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                ))
            })
            .optional()?;
        let Some((rowid, id, sealed)) = next else {
            return Ok(());
        };
        after = rowid;
        if staged(dir, &id).is_some_and(|path| write(dir, &path, &sealed).is_ok()) {
            conn.execute(
                "UPDATE host_files SET sealed = NULL WHERE rowid = ?1",
                [rowid],
            )?;
        }
    }
}

/// The ciphertext and its name are on disk before the row forgets it.
fn write(dir: &Path, path: &Path, sealed: &[u8]) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let next = path.with_extension("sealing");
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        options.mode(0o600);
    }
    let mut file = options.open(&next)?;
    file.write_all(sealed)?;
    file.sync_all()?;
    drop(file);
    fs::rename(next, path)?;
    sync_dir(dir)
}

/// Puts a rename in `dir` on disk, as a commit that relies on it needs.
/// Windows cannot open a directory to flush it; NTFS journals the rename
/// itself, so there it is skipped.
pub(crate) fn sync_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    fs::File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}
