//! Re-admission after the offline install misses its ordered Removes
//! (ARCHITECTURE.md D5, §8; docs/guidelines/delivery.md D6).

use std::time::Duration;

use ed25519_dalek::SigningKey;
use flare_core::TestClock;
use flare_core::net::{Body, Client, Signer};
use flare_core::outcome::{ChatState, MessageState, RelinkDevice};
use flare_core::secrets::SecretStore;
use reqwest::Method;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::json;
use zeroize::Zeroizing;

use super::roster::{roster, store, subject};
use crate::support::devices::link_install;
use crate::support::people::{chat_named, connect, create_account, has_message, send};
use crate::support::{Cell, Device, eventually};

const DAY: u64 = 24 * 60 * 60;

fn observed(device: &Device, chat: Option<&str>, key: &[u8; 32]) -> Option<u64> {
    store(device)
        .query_row(
            "SELECT at FROM leaf_commits WHERE leaf_key = ?1 AND chat_id =
             coalesce(?2, (SELECT id FROM chats WHERE kind = 'own'))",
            params![key, chat],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .unwrap()
        .map(|at| u64::try_from(at).unwrap())
}

fn cursor(device: &Device) -> i64 {
    store(device)
        .query_row("SELECT since_seq FROM account", [], |row| row.get(0))
        .unwrap()
}

// Drop the cell's genuine queued commits through the real ACK endpoint,
// leaving the stopped install's cursor and MLS database untouched. On
// resume the cell reports the same sequence gap as for an expired prefix.
async fn skip_offline_commits(cell: &Cell, laptop: &Device, device_id: &str, chat_id: &str) -> i64 {
    let ids: (String, String) = store(laptop)
        .query_row(
            "SELECT o.group_id, c.group_id FROM own_group o JOIN chats c ON c.id = ?1",
            [chat_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let through = {
        let conn =
            Connection::open_with_flags(cell.database(), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let mut pending = conn
            .prepare(
                "SELECT i.seq, i.kind, i.group_id FROM mailbox_items i
                 JOIN mailboxes m USING (mailbox_id) WHERE m.device_id = ?1 AND i.seq > ?2
                 ORDER BY i.seq",
            )
            .unwrap();
        let items = pending
            .query_map(params![device_id, cursor(laptop)], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        for id in [&ids.0, &ids.1] {
            assert!(
                items
                    .iter()
                    .any(|(_, kind, group)| kind == "commit" && group.as_ref() == Some(id))
            );
        }
        items.last().unwrap().0
    };
    let vault = Zeroizing::new(laptop.secrets.get("account").unwrap().unwrap());
    let key = SigningKey::from_bytes(vault[65..97].try_into().unwrap());
    let ack = Client::new(cell.addr.clone())
        .unwrap()
        .signed(
            &Signer {
                key: &key,
                keyid: device_id,
            },
            Method::POST,
            "/v1/mailbox/acks",
            Some(Body::json(&json!({ "through_seq": through })).unwrap()),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(ack.status, 204);
    through
}

#[tokio::test]
async fn an_offline_device_rejoins_with_both_removes_missing() {
    let cell = Cell::start().await;
    let clock = TestClock::new();
    let install = || Device::new(&cell.addr).with_clock(clock.clone());
    let (phone, laptop, ben) = (install(), install(), install());
    let phone_running = phone.start();
    let ben_running = ben.start();
    create_account(&phone_running.core, "Ana").await;
    create_account(&ben_running.core, "Ben").await;
    let (phone_chat, ben_chat) = connect(&phone_running, &ben_running).await;
    link_install(&laptop, &phone_running, "Laptop").await;
    let laptop_running = laptop.start();
    let laptop_chat = eventually("the laptop has Ana's chat", || async {
        chat_named(&laptop_running.core, "Ben")
            .await
            .filter(|chat| chat.state == ChatState::Active)
            .map(|chat| chat.id)
    })
    .await;

    let (phone_key, laptop_key, ben_key) = (subject(&phone), subject(&laptop), subject(&ben));
    send(&ben_running.core, &ben_chat, "Kept across the absence").await;
    has_message(
        &laptop_running.core,
        &laptop_chat,
        "Kept across the absence",
        MessageState::Received,
    )
    .await;
    let device_id: String = store(&laptop)
        .query_row("SELECT device_id FROM account", [], |row| row.get(0))
        .unwrap();
    laptop_running.stop().await;
    let old_cursor = cursor(&laptop);
    let before_own = roster(&laptop, None).unwrap();
    let before_chat = roster(&laptop, Some(&laptop_chat)).unwrap();
    assert_eq!(observed(&laptop, None, &phone_key), Some(0));
    assert_eq!(observed(&laptop, Some(&laptop_chat), &ben_key), Some(0));

    let week = 21 * DAY;
    clock.advance(Duration::from_secs(week));
    eventually(
        "the survivors update while the laptop is offline",
        || async {
            (observed(&phone, None, &phone_key) == Some(week)
                && [phone_key, ben_key]
                    .iter()
                    .all(|key| observed(&phone, Some(&phone_chat), key) == Some(week)))
            .then_some(())
        },
    )
    .await;
    let rejoin_at = 31 * DAY;
    clock.advance(Duration::from_secs(rejoin_at - week));
    eventually("the real cell orders both Removes", || async {
        [None, Some(phone_chat.as_str())]
            .into_iter()
            .all(|chat| roster(&phone, chat).is_some_and(|r| !r.refs.contains_key(&laptop_key)))
            .then_some(())
    })
    .await;
    let skipped = skip_offline_commits(&cell, &laptop, &device_id, &laptop_chat).await;
    assert_eq!(cursor(&laptop), old_cursor);
    assert_eq!(roster(&laptop, None).unwrap(), before_own);
    assert_eq!(roster(&laptop, Some(&laptop_chat)).unwrap(), before_chat);

    eventually(
        "the phone explicitly re-admits the offline laptop",
        || async {
            match phone_running.core.relink_device(&device_id).await {
                RelinkDevice::Linked => Some(()),
                RelinkDevice::Pending | RelinkDevice::RateLimited => None,
                other => panic!("linking back the quiet laptop: {other:?}"),
            }
        },
    )
    .await;
    let laptop_running = laptop.start();
    for (phone_id, laptop_id, old) in [
        (None, None, before_own),
        (
            Some(phone_chat.as_str()),
            Some(laptop_chat.as_str()),
            before_chat,
        ),
    ] {
        let expected = eventually("the phone sees the laptop's new admission", || async {
            roster(&phone, phone_id).filter(|r| {
                r.refs
                    .get(&laptop_key)
                    .is_some_and(|reference| reference != &old.refs[&laptop_key])
            })
        })
        .await;
        let recovered = eventually("the stale laptop installs the replacement tree", || async {
            roster(&laptop, laptop_id)
                .filter(|r| r.epoch >= expected.epoch && r.refs == expected.refs)
        })
        .await;
        for key in recovered.refs.keys() {
            assert_eq!(observed(&laptop, laptop_id, key), Some(rejoin_at));
        }
    }
    assert!(cursor(&laptop) > skipped);
    has_message(
        &laptop_running.core,
        &laptop_chat,
        "Kept across the absence",
        MessageState::Received,
    )
    .await;
    send(&ben_running.core, &ben_chat, "New epoch, same chat").await;
    has_message(
        &laptop_running.core,
        &laptop_chat,
        "New epoch, same chat",
        MessageState::Received,
    )
    .await;
}
