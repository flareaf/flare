//! Exercise the iOS cutover on a synthetic encrypted store (E2; docs/app-push.md).

use std::time::Duration;

use rusqlite::params;

use super::*;
use crate::notify::{Drained, drain_headless};
use crate::secrets::MemorySecrets;
use crate::vault::ITEM;

#[tokio::test]
async fn interrupted_rebase_blocks_drains_and_keeps_live_ciphertext_out_of_gc()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let old = tmp.path().join("old");
    let new = tmp.path().join("new");
    let old_cache = old.join("media");
    let new_cache = new.join("media");
    let old_uploads = old.join("blobs/outgoing");
    let new_uploads = new.join("blobs/outgoing");
    let sibling_cache = tmp.path().join("old-sibling/media");
    let bytes = [1; 97];
    let vault = Vault::decode(&bytes)
        .ok_or("invalid fixture vault")?
        .into_vault();
    let secrets = MemorySecrets::default();
    secrets.put(ITEM, &bytes).map_err(|_| "fixture keychain")?;
    let acquire = || async { ExclusiveWriter::acquire(&new).await.map_err(|_| "writer") };

    let writer = acquire().await?;
    let database = new.join("flare.db");
    let open = |writer: &ExclusiveWriter| {
        Store::open_locked(&database, &vault.store_key, &writer.writer).map_err(|_| "SQLCipher")
    };
    let store = open(&writer)?;
    let conn = store.conn();
    conn.execute_batch(
        "INSERT INTO chats (id, group_id, mls_group_id, created_at, updated_at, state, kind)
         VALUES ('chat', 'group', x'01', 0, 0, 'active', 'person');
         INSERT INTO messages (chat_id, id, mine, text, at, state)
         VALUES ('chat', 'message', 0, '', 1, 'received');",
    )?;
    for (index, transfer, path) in [
        (0, "live", old_cache.join("live.sealed")),
        (1, "staged", old_uploads.join("staged.sealed")),
        (2, "sibling", sibling_cache.join("sibling.sealed")),
        (3, "new", new_cache.join("new.sealed")),
        (4, "wrong", old_cache.join("someone-else.sealed")),
    ] {
        conn.execute(
            "INSERT INTO attachments (chat_id, message_id, idx, media_type, size, sealed_len,
                                      transfer_id, local_path, state, at, key, digest)
             VALUES ('chat', 'message', ?1, 'image/png', 42, 128, ?2, ?3, 'cached', 1,
                     zeroblob(32), zeroblob(32))",
            params![index, transfer, path.to_str().ok_or("fixture path")?],
        )?;
    }
    conn.execute(
        "INSERT INTO attachment_gc VALUES ('old', ?1)",
        [old_cache
            .join("old.sealed")
            .to_str()
            .ok_or("fixture path")?],
    )?;
    conn.execute(
        "INSERT INTO uploads (transfer_id, chat_id, path, file_key, digest, plain_len, sealed_len, created_at)
         VALUES ('staged', 'chat', ?1, zeroblob(32), zeroblob(32), 42, 128, 1)",
        [old_uploads.join("staged.sealed").to_str().ok_or("fixture path")?],
    )?;
    writer.begin_relocation()?;
    drop(store);
    drop(writer);

    let drain = || drain_headless(new.clone(), bytes.to_vec(), Duration::from_secs(1));
    assert!(matches!(drain().await, Drained::Failed));
    let writer = acquire().await?;
    let denied = MemorySecrets::default();
    assert!(
        matches!(writer.rebase_media(&old, &denied, ITEM), Err(e) if e.kind() == ErrorKind::PermissionDenied)
    );
    writer.rebase_media(&old, &secrets, ITEM)?;
    // A restart after SQL commit but before marker unlink repeats safely.
    writer.rebase_media(&old, &secrets, ITEM)?;

    let store = open(&writer)?;
    let conn = store.conn();
    let attachment_paths = paths(conn, "SELECT local_path FROM attachments ORDER BY idx")?;
    assert_eq!(
        attachment_paths,
        [
            new_cache.join("live.sealed"),
            new_uploads.join("staged.sealed"),
            sibling_cache.join("sibling.sealed"),
            new_cache.join("new.sealed"),
            old_cache.join("someone-else.sealed"),
        ]
    );
    let gc = paths(conn, "SELECT local_path FROM attachment_gc")?;
    assert_eq!(gc, [new_cache.join("old.sealed")]);
    let upload = conn.query_row("SELECT path FROM uploads", [], |row| {
        row.get::<_, String>(0)
    })?;
    assert_eq!(Path::new(&upload), new_uploads.join("staged.sealed"));
    // Close all SQLite handles before exposing the profile again.
    drop(store);
    writer.finish_relocation()?;
    drop(writer);
    assert!(matches!(drain().await, Drained::NoAccount));
    Ok(())
}

fn paths(conn: &rusqlite::Connection, sql: &str) -> rusqlite::Result<Vec<std::path::PathBuf>> {
    let mut statement = conn.prepare(sql)?;
    statement
        .query_map([], |row| {
            Ok(std::path::PathBuf::from(row.get::<_, String>(0)?))
        })?
        .collect()
}
