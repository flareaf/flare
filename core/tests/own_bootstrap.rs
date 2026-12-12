//! Own-group provisioning across a lost reply and a real restart
//! (docs/guidelines/delivery.md D15; docs/guidelines/envelopes.md E2).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::path::Path;

use flare_core::codec::{b64url, unb64url};
use flare_core::outcome::{Chats, GroupInfoResult, Messages};
use flare_core::secrets::SecretStore;
use openmls::prelude::{GroupId, MlsGroup};
use openmls_memory_storage::MemoryStorage;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};
use support::people::create_account;
use support::proxy::{Proxy, Seen};
use support::{Cell, Device, eventually};

const CREATE: &str = "PUT /v1/groups/creation/";

#[derive(Debug, PartialEq, Eq)]
struct Own {
    key: String,
    mls_group_id: Vec<u8>,
    member_ref: String,
    delivery_token_hash: String,
    group_id: Option<String>,
}

fn store(device: &Device) -> Connection {
    let conn = Connection::open(device.dir.path().join("flare.db")).unwrap();
    let vault = zeroize::Zeroizing::new(device.secrets.get("account").unwrap().unwrap());
    let key: String = vault[1..33]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    conn.execute_batch(&format!("PRAGMA key = \"x'{key}'\";"))
        .unwrap();
    conn
}

fn own(device: &Device) -> Option<Own> {
    store(device)
        .query_row(
            "SELECT creation_key, mls_group_id, member_ref, delivery_token_hash, group_id
             FROM own_group",
            [],
            |row| {
                Ok(Own {
                    key: row.get(0)?,
                    mls_group_id: row.get(1)?,
                    member_ref: row.get(2)?,
                    delivery_token_hash: row.get(3)?,
                    group_id: row.get(4)?,
                })
            },
        )
        .optional()
        .unwrap()
}

fn assert_epoch_zero(device: &Device, own: &Own) {
    let conn = store(device);
    let mut stmt = conn.prepare("SELECT key, value FROM mls").unwrap();
    let storage = MemoryStorage::default();
    *storage.values.write().unwrap() = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let group = MlsGroup::load(&storage, &GroupId::from_slice(&own.mls_group_id))
        .unwrap()
        .expect("saved MLS group");
    assert_eq!(group.epoch().as_u64(), 0);
    assert_eq!(group.members().count(), 1);
}

fn creates(proxy: &Proxy) -> Vec<Seen> {
    proxy
        .seen
        .lock()
        .unwrap()
        .iter()
        .filter(|seen| seen.request.starts_with(CREATE))
        .cloned()
        .collect()
}

async fn start_cell(db: &Path) -> (Cell, Proxy, Device) {
    let cell = Cell::start_with(&[("FLARE_DB", db.to_str().unwrap())]).await;
    let proxy = Proxy::start(cell.port).await;
    let mut addr = cell.addr.clone();
    addr.base = proxy.base.clone();
    let device = Device::new(&addr);
    (cell, proxy, device)
}

fn assert_delivery(db: &Path, group_id: &str, own: &Own) {
    let conn = Connection::open(db).unwrap();
    let group: (String, i64, Vec<u8>) = conn
        .query_row(
            "SELECT group_id, epoch, token_hash FROM groups",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(group.0, group_id);
    assert_eq!(group.1, 0);
    assert_eq!(b64url(&group.2), own.delivery_token_hash);
    let mut select = conn
        .prepare("SELECT group_id, member_ref, mailbox_id IS NOT NULL FROM group_members")
        .unwrap();
    let memberships = select
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, bool>(2)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        memberships,
        [(group_id.to_owned(), own.member_ref.clone(), true)]
    );
    let count: u32 = conn
        .query_row("SELECT count(*) FROM groups", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 1);
}

async fn assert_hidden(core: &flare_core::Core, device: &Device, group_id: &str, own: &Own) {
    assert!(matches!(core.chats().await, Chats::Ok { chats } if chats.is_empty()));
    for id in [group_id, &b64url(&own.mls_group_id)] {
        assert_eq!(core.group_info(id).await, GroupInfoResult::NotFound);
        assert!(matches!(
            core.messages(id, None, None).await,
            Messages::NotFound
        ));
    }
    let conn = store(device);
    let count: u32 = conn
        .query_row(
            "SELECT count(*) FROM chats WHERE kind = 'own' AND group_id = ?1 AND mls_group_id = ?2",
            rusqlite::params![group_id, own.mls_group_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
}

#[tokio::test]
async fn lost_creation_reply_replays_the_same_group_after_restart() {
    let server = tempfile::tempdir().unwrap();
    let db = server.path().join("flare.db");
    let (_cell, proxy, device) = start_cell(&db).await;
    *proxy.lose.lock().unwrap() = Some(CREATE.to_owned());
    let first = device.start();
    create_account(&first.core, "Ann").await;
    let accepted = eventually(
        "the cell accepted creation but its reply was lost",
        || async { creates(&proxy).into_iter().find(|seen| seen.lost) },
    )
    .await;
    first.stop().await;
    assert!(accepted.status.starts_with("HTTP/1.1 201"));
    assert!(accepted.signed);
    let answer: Value = serde_json::from_str(&accepted.body).unwrap();
    let group_id = answer["group_id"].as_str().unwrap();
    assert_eq!(answer["epoch"], 0);
    let mut pending = own(&device).unwrap();
    assert_eq!(pending.group_id, None);
    assert_eq!(unb64url(&pending.key).unwrap().len(), 32);
    assert_eq!(
        accepted.request,
        format!("{CREATE}{} HTTP/1.1", pending.key)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(accepted.creation_body.as_deref().unwrap()).unwrap(),
        json!({"member_ref": pending.member_ref, "delivery_token_hash": pending.delivery_token_hash})
    );
    assert_epoch_zero(&device, &pending);
    assert_delivery(&db, group_id, &pending);

    let reopened = device.start();
    let provisioned = eventually("the replay's id was stored", || async {
        own(&device).filter(|row| row.group_id.is_some())
    })
    .await;
    let attempts = creates(&proxy);
    let [first, replay] = attempts.as_slice() else {
        panic!("expected one acceptance and one replay: {attempts:?}");
    };
    assert_eq!(first.request, replay.request);
    assert_eq!(first.creation_body, replay.creation_body);
    assert!(replay.signed && !replay.lost && replay.status.starts_with("HTTP/1.1 200"));
    assert_eq!(serde_json::from_str::<Value>(&replay.body).unwrap(), answer);
    pending.group_id = Some(group_id.to_owned());
    assert_eq!(provisioned, pending);
    assert_epoch_zero(&device, &provisioned);
    assert_delivery(&db, group_id, &provisioned);
    assert_hidden(&reopened.core, &device, group_id, &provisioned).await;
}

// Rebuild the fixture from the frozen F1 schema, not by reversing today's
// migrations. Future tables or columns cannot escape this version boundary.
fn restore_f1_schema(device: &Device) {
    let mut conn = store(device);
    conn.execute_batch("PRAGMA foreign_keys = OFF; PRAGMA temp_store = MEMORY;")
        .unwrap();
    let tx = conn.transaction().unwrap();
    tx.execute_batch(
        "CREATE TEMP TABLE published_account AS
             SELECT id, name, cell_host, server, cells, device_id, since_seq, created_at,
                    mailbox_generation FROM main.account;
         CREATE TEMP TABLE published_packages AS
             SELECT server_ref, mls_ref, bytes, last_resort, uploaded, created_at
             FROM main.key_packages;
         CREATE TEMP TABLE published_mls AS SELECT key, value FROM main.mls;",
    )
    .unwrap();
    // Dropping an FTS virtual table also drops its shadow tables.
    let clear: String = tx
        .query_row(
            "SELECT group_concat(
                 printf('DROP %s main.\"%w\";', CASE type WHEN 'view' THEN 'VIEW' ELSE 'TABLE' END, name),
                 char(10) ORDER BY type = 'view' DESC, type = 'virtual' DESC)
             FROM pragma_table_list WHERE schema = 'main'
               AND type IN ('table', 'view', 'virtual') AND name NOT LIKE 'sqlite_%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    tx.execute_batch(&clear).unwrap();
    tx.execute_batch(include_str!("support/f1_store.sql"))
        .unwrap();
    tx.execute_batch(
        "INSERT INTO main.account SELECT * FROM temp.published_account;
         INSERT INTO main.key_packages SELECT * FROM temp.published_packages;
         INSERT INTO main.mls SELECT * FROM temp.published_mls;",
    )
    .unwrap();
    tx.commit().unwrap();
}

#[tokio::test]
async fn a_published_f1_install_bootstraps_in_place() {
    let server = tempfile::tempdir().unwrap();
    let db = server.path().join("flare.db");
    let (_cell, proxy, device) = start_cell(&db).await;
    let (old, _) = device.open();
    create_account(&old, "Ann").await;
    let before = old.account().await;
    drop(old);
    assert!(own(&device).is_none());
    restore_f1_schema(&device);
    assert!(creates(&proxy).is_empty());

    let upgraded = device.start();
    assert_eq!(
        upgraded.core.account().await,
        before,
        "the F1 store reopens"
    );
    let provisioned = eventually("the F1 install provisioned an internal group", || async {
        own(&device).filter(|row| row.group_id.is_some())
    })
    .await;
    let attempts = creates(&proxy);
    let [accepted] = attempts.as_slice() else {
        panic!("expected one creation: {attempts:?}");
    };
    assert!(accepted.signed && accepted.status.starts_with("HTTP/1.1 201"));
    assert_eq!(upgraded.core.account().await, before);
    let group_id = provisioned.group_id.as_deref().unwrap();
    assert_epoch_zero(&device, &provisioned);
    assert_delivery(&db, group_id, &provisioned);
    assert_hidden(&upgraded.core, &device, group_id, &provisioned).await;
}
