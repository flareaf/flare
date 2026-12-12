//! Existing received media and settled sender ciphertext survive the cache
//! migration (docs/guidelines/envelopes.md E2; wireframes 9.3, 9.8).

use super::{Connection, MIGRATIONS, StoreError, migrate};
use crate::outcome::AttachmentState;
use crate::store::attachments::incoming;
use std::path::Path;

#[test]
fn migration_queues_existing_received_photos_and_adopts_only_settled_sends()
-> Result<(), StoreError> {
    let mut conn = Connection::open_in_memory()?;
    conn.pragma_update(None, "foreign_keys", true)?;
    let old_version = MIGRATIONS
        .iter()
        .position(|migration| *migration == incoming::MIGRATION)
        .ok_or(StoreError::Db)?;
    for migration in &MIGRATIONS[..old_version] {
        conn.execute_batch(migration)?;
    }
    conn.pragma_update(None, "user_version", old_version as u32)?;
    conn.execute_batch(
        "INSERT INTO chats (id, group_id, mls_group_id, created_at, updated_at, state, kind)
         VALUES ('chat', 'group', x'01', 0, 0, 'active', 'person');
         INSERT INTO messages (chat_id, id, mine, text, at, state)
         VALUES ('chat', 'received', 0, '', 1, 'received'),
                ('chat', 'settled', 1, '', 2, 'sent'),
                ('chat', 'pending', 1, '', 3, 'sending');
         INSERT INTO attachments (chat_id, message_id, idx, media_type, size, blob_id, key, digest,
                                  sealed_len, transfer_id, local_path, state, at)
         VALUES ('chat', 'received', 0, 'image/png', 42, 'blob', zeroblob(32), zeroblob(32),
                 128, NULL, NULL, 'remote', 1),
                ('chat', 'settled', 0, 'image/png', 42, 'blob', zeroblob(32), zeroblob(32),
                 128, 'a', 'staging/a.sealed', 'sent', 2),
                ('chat', 'pending', 0, 'image/png', 42, 'blob', zeroblob(32), zeroblob(32),
                 128, 'b', 'staging/b.sealed', 'sent', 3);",
    )?;
    migrate(&mut conn)?;
    // The network a store last reported is forgotten: nothing fetches by
    // itself until a network is known again.
    assert!(incoming::due(&conn, 10, &[], 4)?.is_empty());
    crate::media::prefs::set_network(&conn, crate::outcome::Network::Wifi)?;
    crate::media::prefs::refresh_wants(&conn)?;
    let due = incoming::due(&conn, 10, &[], 4)?;
    assert_eq!(
        due.iter()
            .map(|row| row.message_id.as_str())
            .collect::<Vec<_>>(),
        ["received"]
    );
    let settled = incoming::get(&conn, "chat", "settled", 0, 10)?.ok_or(StoreError::Db)?;
    assert_eq!(settled.state, AttachmentState::Cached);
    assert_eq!(settled.path.as_deref(), Some(Path::new("staging/a.sealed")));
    let pending = incoming::get(&conn, "chat", "pending", 0, 10)?.ok_or(StoreError::Db)?;
    assert_eq!(pending.state, AttachmentState::Sent);
    Ok(())
}
