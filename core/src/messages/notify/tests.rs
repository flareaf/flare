//! Notification policy reads only local settings after decryption (Q18; §5).

use super::*;
use crate::content::SyncSetting;
use crate::outcome::ChatKind;
use crate::store::Store;
use std::path::Path;

const GROUP: &str = "aaaaaaaaaaaaaaaaaaaaaaaaae@localhost:4181";

fn store() -> Result<Store, StoreError> {
    let mut store = Store::open(Path::new(":memory:"), &[9; 32])?;
    store.tx(|tx| {
        chats::insert(
            tx,
            &chats::NewChat {
                id: "room",
                group_id: Some(GROUP),
                mls_group_id: b"room",
                peer_identity: None,
                name_from_invite: None,
                kind: ChatKind::Group,
            },
            1,
        )
    })?;
    Ok(store)
}

#[test]
fn an_unset_level_is_all() -> Result<(), StoreError> {
    let store = store()?;
    let conn = store.conn();
    let chat = chats::by_id(conn, "room")?.ok_or(StoreError::Db)?;
    assert_eq!(level(conn, Some(GROUP))?, NotifyLevel::All);
    assert!(should_notify(conn, &chat, false)?);
    let preferred = key(GROUP);
    assert_ne!(preferred, key("aaaaaaaaaaaaaaaaaaaaaaaaae@other.example"));
    assert!(is_key(&preferred));
    Ok(())
}

#[test]
fn mentions_only_notifies_a_mention_alone() -> Result<(), StoreError> {
    let store = store()?;
    let conn = store.conn();
    let chat = chats::by_id(conn, "room")?.ok_or(StoreError::Db)?;
    let mut set = SyncSetting {
        value: "mentions".into(),
        at: 4,
        credential: String::new(),
        signature: String::new(),
    };
    assert!(settings::put(conn, &key(GROUP), &set, &[1; 32])?);
    assert!(!should_notify(conn, &chat, false)?);
    assert!(should_notify(conn, &chat, true)?);
    set.at += 1;
    set.value = "none".into();
    assert!(settings::put(conn, &key(GROUP), &set, &[1; 32])?);
    assert!(!should_notify(conn, &chat, false)?);
    assert!(!should_notify(conn, &chat, true)?);
    Ok(())
}

#[test]
fn a_mute_silences_until_its_deadline_and_keeps_the_base_level() -> Result<(), StoreError> {
    let store = store()?;
    let conn = store.conn();
    let chat = chats::by_id(conn, "room")?.ok_or(StoreError::Db)?;
    let muted = mute_key(GROUP);
    assert!(is_mute_key(&muted) && !is_key(&muted) && muted != key(GROUP));
    let mut set = SyncSetting {
        value: "5000".into(),
        at: 4,
        credential: String::new(),
        signature: String::new(),
    };
    assert!(settings::put(conn, &muted, &set, &[1; 32])?);
    assert_eq!(level(conn, Some(GROUP))?, NotifyLevel::All);
    assert_eq!(mute_until(conn, Some(GROUP), 4_999)?, Some(5_000));
    assert!(!should_alert(conn, &chat, true, Some(4_999))?);
    // Waiting on me is never muted, nor a silent update to a shown alert.
    assert!(should_notify(conn, &chat, false)?);
    assert!(should_alert(conn, &chat, false, None)?);
    assert_eq!(mute_until(conn, Some(GROUP), 5_000)?, None);
    assert!(should_alert(conn, &chat, false, Some(5_000))?);
    set.at += 1;
    set.value = "0".into();
    assert!(settings::put(conn, &muted, &set, &[1; 32])?);
    assert!(should_alert(conn, &chat, false, Some(1))?);
    Ok(())
}

#[test]
fn a_deadline_is_canonical_and_bounded_by_its_stamp_and_the_local_clock() {
    assert_eq!(parse_mute("0"), Some(0));
    assert_eq!(parse_mute("1767225600000"), Some(1_767_225_600_000));
    for bad in ["", "01", "-1", "+5", "1.5", "9223372036854775808", "soon"] {
        assert_eq!(parse_mute(bad), None, "{bad:?}");
    }
    assert!(mute_acceptable("0", 1, 1));
    assert!(mute_acceptable(&(1 + MAX_MUTE_MS).to_string(), 1, 1));
    assert!(!mute_acceptable(&(2 + MAX_MUTE_MS).to_string(), 1, 1));
    let ahead = 1 + MAX_CLOCK_AHEAD_MS;
    assert!(mute_acceptable("0", ahead, 1));
    assert!(!mute_acceptable("0", ahead + 1, 1));
}
