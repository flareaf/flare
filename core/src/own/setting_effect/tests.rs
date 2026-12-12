//! A synced mute is bounded by this device's own clock (ARCHITECTURE.md D5;
//! docs/guidelines/envelopes.md E4).

use std::path::Path;

use super::*;
use crate::store::Store;

const GROUP: &str = "aaaaaaaaaaaaaaaaaaaaaaaaae@localhost:4181";
const NOW: u64 = 1_767_225_600_000;
const HOUR: u64 = 3_600_000;
const DAY: u64 = 24 * HOUR;

fn version(until: u64, at: u64) -> SyncSetting {
    SyncSetting {
        value: until.to_string(),
        at,
        credential: String::new(),
        signature: String::new(),
    }
}

#[test]
fn a_fast_clocked_mute_never_outranks_a_clear() -> Result<(), StoreError> {
    let key = notify::mute_key(GROUP);
    // A sibling whose clock runs a day fast mutes for "an hour".
    let fast = version(NOW + DAY + HOUR, NOW + DAY);
    let clear = version(0, NOW);
    for order in [[&clear, &fast], [&fast, &clear]] {
        let store = Store::open(Path::new(":memory:"), &[9; 32])?;
        let conn = store.conn();
        for each in order {
            merge_setting_at(conn, &key, each, &[1; 32], NOW)?;
        }
        let held = settings::get(conn, &key)?.map(|(value, _)| value);
        assert_eq!(held.as_deref(), Some("0"));
        assert_eq!(notify::mute_until(conn, Some(GROUP), NOW + HOUR)?, None);
    }
    Ok(())
}

#[test]
fn a_mute_within_the_clock_allowance_still_ends_within_the_bound() -> Result<(), StoreError> {
    let store = Store::open(Path::new(":memory:"), &[9; 32])?;
    let conn = store.conn();
    let key = notify::mute_key(GROUP);
    let ahead = NOW + 60_000;
    let too_long = version(ahead + 367 * DAY, ahead);
    assert!(merge_setting_at(conn, &key, &too_long, &[1; 32], NOW)?.is_none());
    assert!(settings::get(conn, &key)?.is_none());
    let hour = version(NOW + HOUR, ahead);
    assert!(merge_setting_at(conn, &key, &hour, &[1; 32], NOW)? == Some(SettingImpact::Chats));
    assert_eq!(
        notify::mute_until(conn, Some(GROUP), NOW)?,
        Some(NOW + HOUR)
    );
    Ok(())
}

/// The one signed version `writer` holds for `key`, as a sibling receives it.
fn sent(writer: &Connection, key: &str) -> Result<SyncSetting, StoreError> {
    settings::page(writer, "", 10)?
        .into_iter()
        .find(|(held, _)| held == key)
        .map(|(_, version)| version)
        .ok_or(StoreError::Db)
}

#[test]
fn a_clear_from_a_fast_clock_is_resent_once_the_clock_is_right() -> Result<(), StoreError> {
    use crate::own::state::write_fresh_setting;
    let device = ed25519_dalek::SigningKey::from_bytes(&[2; 32]);
    let writer = device.verifying_key().to_bytes();
    let key = notify::mute_key(GROUP);
    let phone = Store::open(Path::new(":memory:"), &[9; 32])?;
    let laptop = Store::open(Path::new(":memory:"), &[8; 32])?;
    let (phone, laptop) = (phone.conn(), laptop.conn());
    let deliver = |now: u64| -> Result<(), StoreError> {
        merge_setting_at(laptop, &key, &sent(phone, &key)?, &writer, now)?;
        Ok(())
    };

    let until = NOW + HOUR;
    write_fresh_setting(phone, &key, &until.to_string(), NOW, b"cred", &device)?;
    deliver(NOW)?;
    assert_eq!(notify::mute_until(laptop, Some(GROUP), NOW)?, Some(until));

    // The phone's clock jumps a day ahead: its clear holds there, but the
    // laptop refuses the version and stays muted.
    write_fresh_setting(phone, &key, "0", NOW + DAY, b"cred", &device)?;
    deliver(NOW + 1)?;
    assert_eq!(notify::mute_until(phone, Some(GROUP), NOW)?, None);
    assert_eq!(
        notify::mute_until(laptop, Some(GROUP), NOW + 1)?,
        Some(until)
    );

    // The clock is right again: the same clear is signed afresh, with a time
    // the laptop accepts, and the laptop clears too.
    write_fresh_setting(phone, &key, "0", NOW + 2, b"cred", &device)?;
    assert_eq!(sent(phone, &key)?.at, NOW + 2);
    deliver(NOW + 2)?;
    assert_eq!(notify::mute_until(laptop, Some(GROUP), NOW + 2)?, None);
    Ok(())
}

#[test]
fn a_retired_backup_setting_is_neither_stored_nor_exported() -> Result<(), StoreError> {
    let store = Store::open(Path::new(":memory:"), &[9; 32])?;
    let conn = store.conn();
    let incoming = SyncSetting {
        value: "aaaaaaaaaaaaaaaaaaaaaaaaae@localhost:4181".into(),
        at: NOW,
        credential: String::new(),
        signature: String::new(),
    };
    for key in ["backup_device", "backup_enabled", "backup_media"] {
        assert!(merge_setting_at(conn, key, &incoming, &[1; 32], NOW)?.is_none());
        assert!(settings::get(conn, key)?.is_none());
    }
    // Linked-history account data exports exactly these pages.
    assert!(settings::page(conn, "", 128)?.is_empty());
    Ok(())
}
