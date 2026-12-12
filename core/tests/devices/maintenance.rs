//! Weekly key updates, quiet leaves, and sibling catch-up on a real cell
//! (ARCHITECTURE.md D5, §8; docs/guidelines/delivery.md D2, D15).

#[path = "maintenance/restart.rs"]
mod restart;

use std::time::Duration;

use flare_core::codec::sha256;
use flare_core::outcome::{ChatState, Devices, GroupChange, MessageState, RelinkDevice};
use flare_core::{Core, TestClock};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

use super::roster::{Roster, catch_up, roster, store, subject};
use crate::support::devices::link_install;
use crate::support::people::{chat_named, connect, create_account, has_message, send};
use crate::support::{Cell, Device, Running, eventually};

const MINUTE: u64 = 60;
const HOUR: u64 = 60 * MINUTE;
const DAY: u64 = 24 * HOUR;

fn install(cell: &Cell, clock: &TestClock) -> Device {
    Device::new(&cell.addr).with_clock(clock.clone())
}

async fn account(install: &Device, name: &str) -> Running {
    let running = install.start();
    create_account(&running.core, name).await;
    running
}

fn advance(clock: &TestClock, seconds: u64) {
    clock.advance(Duration::from_secs(seconds));
}

fn activity(device: &Device, chat: Option<&str>, key: &[u8; 32]) -> Option<u64> {
    store(device)
        .query_row(
            "SELECT l.at FROM leaf_commits l JOIN chats c ON c.id = l.chat_id
             WHERE l.leaf_key = ?1 AND (c.id = ?2 OR (?2 IS NULL AND c.kind = 'own'))",
            params![key, chat],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .unwrap()
        .map(|time| u64::try_from(time).unwrap())
}

fn cell_epoch(cell: &Cell, device: &Device, chat: Option<&str>) -> u64 {
    let group: String = store(device)
        .query_row(
            "SELECT group_id FROM chats WHERE id = ?1 OR (?1 IS NULL AND kind = 'own')",
            [chat],
            |row| row.get(0),
        )
        .unwrap();
    Connection::open_with_flags(cell.database(), OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap()
        .query_row(
            "SELECT epoch FROM groups WHERE group_id = ?1",
            [group],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
        .try_into()
        .unwrap()
}

async fn members(device: &Device, chat: Option<&str>, expected: &[[u8; 32]]) -> Roster {
    eventually(
        "the authenticated tree has the exact device leaves",
        || async {
            roster(device, chat).filter(|tree| {
                tree.refs.len() == expected.len()
                    && expected.iter().all(|key| tree.refs.contains_key(key))
            })
        },
    )
    .await
}

fn rotated(tree: &Roster, before: &Roster, key: &[u8; 32]) -> bool {
    tree.epoch > before.epoch
        && tree
            .encryption_keys
            .get(key)
            .is_some_and(|value| before.encryption_keys.get(key) != Some(value))
}

async fn updates(
    cell: &Cell,
    device: &Device,
    chats: &[Option<&str>],
    previous: Vec<Roster>,
    key: &[u8; 32],
) -> Vec<Roster> {
    let mut current = Vec::new();
    for (chat, before) in chats.iter().copied().zip(previous) {
        let after = eventually(
            "a new accepted epoch rotates the device's MLS key",
            || async { roster(device, chat).filter(|tree| rotated(tree, &before, key)) },
        )
        .await;
        assert_eq!(after.epoch, before.epoch + 1, "one update in {chat:?}");
        assert_eq!(after.refs, before.refs, "an update preserves membership");
        assert_eq!(cell_epoch(cell, device, chat), after.epoch);
        current.push(after);
    }
    current
}

#[tokio::test]
async fn a_week_without_a_commit_brings_updates_on_the_tick_and_on_reopen() {
    let cell = Cell::start().await;
    let clock = TestClock::new();
    let ana = install(&cell, &clock);
    let ben = install(&cell, &clock);
    let cam = install(&cell, &clock);
    let ana_running = account(&ana, "Ana").await;
    let ben_running = account(&ben, "Ben").await;
    let cam_running = account(&cam, "Cam").await;
    let (with_ben, _) = connect(&ana_running, &ben_running).await;
    let (with_cam, _) = connect(&ana_running, &cam_running).await;
    // Leave one possible committer, including across the restart.
    drop((ben_running, cam_running));
    let key = subject(&ana);
    let chats = [None, Some(with_ben.as_str()), Some(with_cam.as_str())];
    advance(&clock, MINUTE);
    let mut baseline = Vec::new();
    for chat in chats {
        baseline.push(
            eventually(
                "the live install has observed its leaf at the initial clock",
                || async {
                    activity(&ana, chat, &key)?;
                    roster(&ana, chat)
                },
            )
            .await,
        );
    }

    advance(&clock, 8 * DAY);
    let after_tick = updates(&cell, &ana, &chats, baseline, &key).await;

    ana_running.stop().await;
    advance(&clock, 8 * DAY);
    for (chat, previous) in chats.into_iter().zip(&after_tick) {
        assert_eq!(roster(&ana, chat).unwrap().epoch, previous.epoch);
    }
    let _reopened = ana.start();
    let _ = updates(&cell, &ana, &chats, after_tick, &key).await;
}

/// Whether `core`'s device list marks device `id` quiet. An install spends
/// one per-device request budget on its acks, sweeps and lists, so a 429 says
/// nothing about the mark: ask again until the cell answers.
async fn device_is_quiet(core: &Core, id: &str) -> Option<bool> {
    let listed = eventually("the cell answers the device list", || async {
        match core.devices().await {
            Devices::RateLimited => None,
            other => Some(other),
        }
    })
    .await;
    match listed {
        Devices::Ok { devices } => devices
            .into_iter()
            .find(|device| device.device_id == id)
            .map(|device| device.quiet),
        _ => None,
    }
}

async fn admitted_chat(device: &Running, name: &str) -> String {
    eventually("the sibling has the active conversation", || async {
        chat_named(&device.core, name)
            .await
            .filter(|chat| chat.state == ChatState::Active)
            .map(|chat| chat.id)
    })
    .await
}

async fn sweep(core: &Core) {
    eventually(
        "ordinary admission completes without restoring a quiet leaf",
        || async { (core.add_own_devices().await == GroupChange::Done).then_some(()) },
    )
    .await;
}

#[tokio::test]
async fn a_quiet_device_leaves_after_thirty_days_and_links_back_from_a_survivor() {
    let cell = Cell::start().await;
    let clock = TestClock::new();
    let phone = install(&cell, &clock);
    let spare = install(&cell, &clock);
    let laptop = install(&cell, &clock);
    let ben = install(&cell, &clock);
    let phone_running = account(&phone, "Ana").await;
    let ben_running = account(&ben, "Ben").await;
    let (phone_chat, ben_chat) = connect(&phone_running, &ben_running).await;
    link_install(&spare, &phone_running, "Spare").await;
    let spare_running = spare.start();
    admitted_chat(&spare_running, "Ben").await;
    link_install(&laptop, &phone_running, "Laptop").await;
    let laptop_running = laptop.start();
    admitted_chat(&laptop_running, "Ben").await;

    let (phone_key, spare_key, laptop_key, ben_key) = (
        subject(&phone),
        subject(&spare),
        subject(&laptop),
        subject(&ben),
    );
    let all_own = [phone_key, spare_key, laptop_key];
    let all_chat = [phone_key, spare_key, laptop_key, ben_key];
    let initial_own = members(&phone, None, &all_own).await;
    let initial_chat = members(&phone, Some(&phone_chat), &all_chat).await;
    let laptop_id = this_device_id(&laptop_running.core).await;
    let phone_id = this_device_id(&phone_running.core).await;
    assert_eq!(activity(&phone, None, &laptop_key), Some(0));
    assert_eq!(
        device_is_quiet(&phone_running.core, &laptop_id).await,
        Some(false)
    );
    laptop_running.stop().await;

    // Freshen only the survivors, so the later deadline can remove exactly
    // one leaf. Their accepted updates must leave the offline leaf alone.
    advance(&clock, 21 * DAY);
    let fresh_own = eventually("both surviving siblings updated the own group", || async {
        roster(&phone, None).filter(|tree| {
            [phone_key, spare_key]
                .iter()
                .all(|key| rotated(tree, &initial_own, key))
        })
    })
    .await;
    let fresh_chat = eventually("all three survivors updated the conversation", || async {
        roster(&phone, Some(&phone_chat)).filter(|tree| {
            [phone_key, spare_key, ben_key]
                .iter()
                .all(|key| rotated(tree, &initial_chat, key))
        })
    })
    .await;
    assert_eq!(fresh_own.refs, initial_own.refs);
    assert_eq!(fresh_chat.refs, initial_chat.refs);
    drop((spare_running, ben_running));

    // Stop the other survivors so this boundary is the phone's deterministic
    // deadline, not whichever jitter wins a race. The due self-update proves
    // that maintenance actually ran one tick before it could remove Laptop.
    let hash = sha256(phone_id.as_bytes());
    let jitter = u64::from(u16::from_be_bytes([hash[0], hash[1]])) % HOUR;
    advance(&clock, 9 * DAY + jitter - MINUTE);
    let before_deadline = updates(&cell, &phone, &[None], vec![fresh_own], &phone_key).await;
    assert!(before_deadline[0].refs.contains_key(&laptop_key));
    advance(&clock, MINUTE + 1);
    let quiet_own = members(&phone, None, &[phone_key, spare_key]).await;
    let quiet_chat = members(&phone, Some(&phone_chat), &[phone_key, spare_key, ben_key]).await;
    assert!(quiet_own.epoch > before_deadline[0].epoch);
    assert!(quiet_chat.epoch > fresh_chat.epoch);
    assert_eq!(cell_epoch(&cell, &phone, None), quiet_own.epoch);
    assert_eq!(
        cell_epoch(&cell, &phone, Some(&phone_chat)),
        quiet_chat.epoch
    );
    for (key, reference) in &quiet_own.refs {
        assert_eq!(reference, &initial_own.refs[key]);
    }
    for (key, reference) in &quiet_chat.refs {
        assert_eq!(reference, &initial_chat.refs[key]);
    }
    assert_eq!(
        device_is_quiet(&phone_running.core, &laptop_id).await,
        Some(true)
    );

    let spare_running = spare.start();
    members(&spare, None, &[phone_key, spare_key]).await;
    eventually("the other survivor sees the ordered quiet hold", || async {
        (device_is_quiet(&spare_running.core, &laptop_id).await == Some(true)).then_some(())
    })
    .await;
    advance(&clock, HOUR + MINUTE);
    sweep(&phone_running.core).await;
    sweep(&spare_running.core).await;
    assert_eq!(roster(&phone, None).unwrap().refs, quiet_own.refs);
    assert_eq!(
        roster(&phone, Some(&phone_chat)).unwrap().refs,
        quiet_chat.refs
    );

    let desk = install(&cell, &clock);
    link_install(&desk, &phone_running, "Desk").await;
    let desk_running = desk.start();
    admitted_chat(&desk_running, "Ben").await;
    let desk_key = subject(&desk);
    members(&desk, None, &[phone_key, spare_key, desk_key]).await;
    assert_eq!(
        device_is_quiet(&desk_running.core, &laptop_id).await,
        Some(true)
    );
    sweep(&desk_running.core).await;
    members(&phone, None, &[phone_key, spare_key, desk_key]).await;
    let all_own = [phone_key, spare_key, laptop_key, desk_key];
    let all_chat = [phone_key, spare_key, laptop_key, ben_key, desk_key];

    let laptop_running = laptop.start();
    eventually(
        "the spare explicitly links the still-registered laptop back",
        || async {
            match spare_running.core.relink_device(&laptop_id).await {
                RelinkDevice::Linked => Some(()),
                RelinkDevice::Pending | RelinkDevice::RateLimited => None,
                other => panic!("linking back the quiet laptop: {other:?}"),
            }
        },
    )
    .await;
    let restored_own = members(&phone, None, &all_own).await;
    let restored_chat = members(&phone, Some(&phone_chat), &all_chat).await;
    assert_ne!(
        restored_own.refs[&laptop_key],
        initial_own.refs[&laptop_key]
    );
    assert_ne!(
        restored_chat.refs[&laptop_key],
        initial_chat.refs[&laptop_key]
    );
    assert_eq!(
        device_is_quiet(&phone_running.core, &laptop_id).await,
        Some(false)
    );
    assert_eq!(
        device_is_quiet(&spare_running.core, &laptop_id).await,
        Some(false)
    );

    let ben_running = ben.start();
    let laptop_chat = admitted_chat(&laptop_running, "Ben").await;
    members(&ben, Some(&ben_chat), &all_chat).await;
    catch_up(&laptop, &laptop_chat, &restored_chat).await;
    send(&laptop_running.core, &laptop_chat, "Back on the laptop").await;
    has_message(
        &ben_running.core,
        &ben_chat,
        "Back on the laptop",
        MessageState::Received,
    )
    .await;
    send(&ben_running.core, &ben_chat, "Welcome back").await;
    has_message(
        &laptop_running.core,
        &laptop_chat,
        "Welcome back",
        MessageState::Received,
    )
    .await;
}

async fn this_device_id(core: &Core) -> String {
    let Devices::Ok { devices } = core.devices().await else {
        panic!("the registered install lists its devices");
    };
    devices
        .into_iter()
        .find(|device| device.this_device)
        .expect("the list includes this device")
        .device_id
}
