//! Local retention boundaries and cache transfer leases (wireframes 9.8;
//! docs/guidelines/envelopes.md E2; delivery.md D11–D13).

use std::path::Path;

use super::*;
use crate::outcome::AttachmentState;
use crate::store::attachments::incoming;
use crate::store::history::rows::tests::{id, live, store};
use crate::store::messages::State;

#[test]
fn keep_cutoff_uses_unix_days_and_hourly_cadence() {
    let now = 40 * DAY_MS;
    assert_eq!(keep_cutoff(now, 0, 0), None);
    assert_eq!(keep_cutoff(now, 0, 365), None);
    assert_eq!(keep_cutoff(now, now + 1, 30), None);
    assert_eq!(keep_cutoff(now, now - HOUR_MS + 1, 30), None);
    assert_eq!(keep_cutoff(now, now - HOUR_MS, 30), Some(10 * DAY_MS));
    let max = u64::MAX;
    assert_eq!(keep_cutoff(max, 0, 365), Some(max - 365 * DAY_MS));
}

fn add_attachment(conn: &Connection, n: u8, at: u64, state: &str) -> Result<(), StoreError> {
    live(conn, "local", n, at, State::Received)?;
    conn.execute(
        "INSERT INTO attachments (chat_id, message_id, idx, media_type, size, blob_id, key, digest,
                                  sealed_len, transfer_id, state, local_path, at, wanted)
         VALUES ('local', ?1, 0, 'image/jpeg', 700, 'opaque', zeroblob(32), zeroblob(32),
                 800, ?1, ?2, 'media/' || ?1 || '.sealed', ?3, 1)",
        params![id(n), state, sql_uint(at)?],
    )?;
    Ok(())
}

#[test]
fn keep_thirty_days_preserves_boundary_and_pending_upload() -> Result<(), StoreError> {
    let mut conn = store()?;
    let now = 41 * DAY_MS;
    let cutoff = keep_cutoff(now, 0, 30).ok_or(StoreError::Db)?;
    add_attachment(&conn, 1, cutoff - 1, "cached")?;
    add_attachment(&conn, 2, cutoff, "cached")?;
    add_attachment(&conn, 3, 40 * DAY_MS, "cached")?;
    add_attachment(&conn, 4, 0, "uploading")?;
    let tx = conn.transaction()?;
    let retired = retire(&tx, now, None, Some(cutoff))?;
    tx.commit()?;
    assert_eq!(retired.bytes, 800);
    assert_eq!(retired.messages["local"], BTreeSet::from([id(1)]));
    assert_eq!(
        usage(&conn, now, 4096)?,
        StorageUsage::Ok {
            total: 5696,
            visual: 1600,
            other: 4096,
            store: 4096,
            chats: vec![StorageChat {
                chat_id: "local".into(),
                name: None,
                total: 1600,
                visual: 1600,
                other: 0,
            }],
        }
    );
    Ok(())
}

#[test]
fn clear_retires_lease_without_deleting_message_or_reenabling_auto() -> Result<(), StoreError> {
    let mut conn = store()?;
    let chat = "local";
    let message = id(1);
    let cache = Path::new("media");
    add_attachment(&conn, 1, 1, "downloading")?;
    let leased = incoming::get(&conn, chat, &message, 0, 1)?.ok_or(StoreError::Db)?;
    let tx = conn.transaction()?;
    let retired = retire(&tx, 1, Some(chat), None)?;
    tx.commit()?;
    assert_eq!(retired.bytes, 0);
    assert!(!incoming::applicable(&conn, &leased, 1)?);
    assert!(!incoming::set_state(
        &conn,
        &leased,
        AttachmentState::Cached,
        Some(0)
    )?);
    assert!(incoming::garbage(&conn, cache, &[&message], 1)?.is_empty());
    assert_eq!(
        incoming::garbage(&conn, cache, &[], 1)?,
        [(message.clone(), cache.join(format!("{message}.sealed")))]
    );
    assert!(messages::get(&conn, chat, &message)?.is_some());
    // Even on a network that downloads photos, a cleared copy stays put.
    prefs::set_network(&conn, crate::outcome::Network::Wifi)?;
    prefs::refresh_wants(&conn)?;
    assert!(incoming::due(&conn, 1, &[], 1)?.is_empty());
    assert!(incoming::want(&conn, chat, &message, 0, 1)?);
    let retry = incoming::get(&conn, chat, &message, 0, 1)?.ok_or(StoreError::Db)?;
    assert!(retry.transfer_id.is_none());
    assert!(retry.path.is_none());
    assert_eq!(retry.wanted, 2);
    Ok(())
}
