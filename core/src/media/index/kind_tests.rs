//! The index files a picture no reader draws with Files, as the app shows it
//! (wireframe 9.6; docs/guidelines/app.md F2; task 19).

use super::{ChatMedia, MediaTab, page};
use crate::store::{StoreError, history::rows::tests::store};
use rusqlite::params;

fn kinds(conn: &rusqlite::Connection, tab: MediaTab) -> Result<Vec<String>, StoreError> {
    let ChatMedia::Ok { items, .. } = page(conn, "local", tab, None, 6)? else {
        return Err(StoreError::Db);
    };
    Ok(items
        .into_iter()
        .map(|item| item.attachment.media_type)
        .collect())
}

#[test]
fn an_unknown_image_type_is_a_file() -> Result<(), StoreError> {
    let conn = store()?;
    conn.execute(
        "INSERT INTO messages (chat_id, id, mine, text, at, state)
         VALUES ('local', 'album', 0, '', 5, 'received')",
        [],
    )?;
    for (idx, kind) in ["IMAGE/AVIF", "image/x-xyz", "video/mp4", "image/svg+xml"]
        .into_iter()
        .enumerate()
    {
        conn.execute(
            "INSERT INTO attachments (chat_id, message_id, idx, at, media_type, name, size,
                                       key, digest, sealed_len, state)
             VALUES ('local', 'album', ?1, 5, ?2, 'file', 42, zeroblob(32), zeroblob(32),
                     128, 'remote')",
            params![idx as u32, kind],
        )?;
    }
    assert_eq!(kinds(&conn, MediaTab::Media)?, ["video/mp4", "IMAGE/AVIF"]);
    assert_eq!(
        kinds(&conn, MediaTab::Files)?,
        ["image/svg+xml", "image/x-xyz"]
    );
    Ok(())
}
