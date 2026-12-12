//! Retriable group creation on a cell (docs/guidelines/delivery.md D17,
//! D20; ARCHITECTURE.md §5, §7), including retries after reopening SQLite.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::http::{Method, StatusCode};
use flare_server::address::GroupId;
use flare_server::store::groups::{FirstMember, GroupCreation};
use flare_server::{refusal, store::StoreError};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use support::client::{Signing, TestClient, b64url};
use support::group::{TestGroup, token_hash};
use support::server::db;
use support::{TestCell, key_package_ref, refused};

fn create_path(key: &[u8; 32]) -> String {
    format!("/v1/groups/creation/{}", b64url(key))
}

fn body(cell: &TestCell) -> Value {
    json!({
        "delivery_token_hash": token_hash(&[7; 32]),
        "member_ref": key_package_ref(b"creator", &cell.host),
    })
}

#[tokio::test]
async fn replay_survives_reopening_the_store_and_returns_epoch_zero() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name).display().to_string();
    let settings = [
        ("FLARE_DB", at("flare.db")),
        ("FLARE_CELL_KEY", at("cell.key")),
    ];
    let cell = TestCell::start_with_settings("cell.test", &settings).await;
    let creator = TestClient::new_account(&cell).await;
    let path = create_path(&[1; 32]);
    let body = body(&cell);
    let first = creator
        .signed(&cell, Method::PUT, &path, Some(body.clone()))
        .await;
    assert_eq!(first.status, StatusCode::CREATED);
    let answer = first.json();
    assert_eq!(answer["epoch"], 0);
    let mut group = TestGroup {
        group_id: answer["group_id"].as_str().unwrap().to_owned(),
        token: [7; 32],
        epoch: 0,
    };
    let commit = group.commit(&cell, vec![], &[]).await;
    assert_eq!(commit.status, StatusCode::OK);
    assert_eq!(commit.json()["epoch"], 1);
    drop(cell);

    let cell = TestCell::start_with_settings("cell.test", &settings).await;
    // Sign a different JSON encoding of the same validated values.
    let encoded = serde_json::to_vec_pretty(&body).unwrap();
    let nonce = creator.nonce(&cell).await;
    let signing = Signing {
        keyid: creator.id(),
        nonce: &nonce,
        created: cell.clock.unix(),
    };
    let request = creator.request(&cell, Method::PUT, &path, Some(&encoded), &signing);
    let replay = cell.send(request).await;
    assert_eq!(replay.status, StatusCode::OK);
    assert_eq!(replay.json(), answer);
}

#[tokio::test]
async fn a_key_binds_the_body_and_is_private_to_the_signing_device() {
    let cell = TestCell::start().await;
    let creator = TestClient::new_account(&cell).await;
    let sibling = creator.add_device(&cell).await;
    let path = create_path(&[2; 32]);
    let body = body(&cell);
    let first = creator
        .signed(&cell, Method::PUT, &path, Some(body.clone()))
        .await;
    assert_eq!(first.status, StatusCode::CREATED);

    for (field, value) in [
        ("delivery_token_hash", token_hash(&[8; 32])),
        (
            "member_ref",
            key_package_ref(b"another creator", &cell.host),
        ),
    ] {
        let mut changed = body.clone();
        changed[field] = json!(value);
        let answer = creator
            .signed(&cell, Method::PUT, &path, Some(changed))
            .await;
        refused(&answer, StatusCode::CONFLICT, "idempotency_key");
    }

    let independent = sibling
        .signed(&cell, Method::PUT, &path, Some(body.clone()))
        .await;
    assert_eq!(independent.status, StatusCode::CREATED);
    assert_ne!(independent.json()["group_id"], first.json()["group_id"]);
    let replay = creator
        .signed(&cell, Method::PUT, &path, Some(body.clone()))
        .await;
    assert_eq!(replay.status, StatusCode::OK);
    assert_eq!(replay.json(), first.json());

    let old = creator
        .signed(&cell, Method::POST, "/v1/groups", Some(body))
        .await;
    assert_eq!(old.status, StatusCode::CREATED);
    assert_eq!(old.json()["epoch"], 0);
    assert_ne!(old.json()["group_id"], first.json()["group_id"]);
}

#[tokio::test]
async fn concurrent_exact_replays_create_one_group() {
    let cell = TestCell::start().await;
    let creator = TestClient::new_account(&cell).await;
    let path = create_path(&[3; 32]);
    let body = body(&cell);
    let (a, b) = tokio::join!(
        creator.signed(&cell, Method::PUT, &path, Some(body.clone())),
        creator.signed(&cell, Method::PUT, &path, Some(body)),
    );
    let mut statuses = [a.status.as_u16(), b.status.as_u16()];
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 201]);
    assert_eq!(a.json(), b.json());
    let rows: i64 = db(&cell)
        .query_row("SELECT COUNT(*) FROM groups", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 1);
}

#[tokio::test]
async fn a_swept_group_no_longer_reserves_its_creation_key() {
    let cell = TestCell::start().await;
    let creator = TestClient::new_account(&cell).await;
    let path = create_path(&[4; 32]);
    let body = body(&cell);
    let first = creator
        .signed(&cell, Method::PUT, &path, Some(body.clone()))
        .await;
    assert_eq!(first.status, StatusCode::CREATED);
    let mut group = TestGroup {
        group_id: first.json()["group_id"].as_str().unwrap().to_owned(),
        token: [7; 32],
        epoch: 0,
    };
    let member_ref = body["member_ref"].as_str().unwrap().to_owned();
    let removed = group.remove(&cell, &[member_ref]).await;
    assert_eq!(removed.status, StatusCode::OK);
    let ended = flare_server::service::groups::ended(&cell.state, cell.clock.now())
        .await
        .unwrap();
    assert_eq!(ended, 1);
    let second = creator.signed(&cell, Method::PUT, &path, Some(body)).await;
    assert_eq!(second.status, StatusCode::CREATED);
    assert_ne!(second.json()["group_id"], group.group_id);
}

#[tokio::test]
async fn creation_keys_must_be_canonical_base64url_of_32_bytes() {
    let cell = TestCell::start().await;
    let creator = TestClient::new_account(&cell).await;
    let valid = create_path(&[0; 32]);
    let noncanonical = format!("{}B", valid.strip_suffix('A').unwrap());
    let short = format!("/v1/groups/creation/{}", b64url(&[0; 31]));
    for path in [format!("{valid}="), noncanonical, short] {
        let answer = creator
            .signed(&cell, Method::PUT, &path, Some(body(&cell)))
            .await;
        refused(&answer, StatusCode::UNPROCESSABLE_ENTITY, "idempotency_key");
    }
}

#[tokio::test]
async fn revocation_between_signature_check_and_write_fences_creation() {
    let cell = TestCell::start().await;
    let owner = TestClient::new_account(&cell).await;
    let sibling = owner.add_device(&cell).await;
    let mailbox = db(&cell)
        .query_row(
            "SELECT mailbox_id FROM mailboxes WHERE device_id = ?1",
            [sibling.id()],
            |row| row.get(0),
        )
        .unwrap();
    let removed = owner
        .signed(
            &cell,
            Method::DELETE,
            &format!("/v1/devices/{}", sibling.id()),
            None,
        )
        .await;
    assert_eq!(removed.status, StatusCode::NO_CONTENT);

    let result = cell
        .state
        .store
        .group_create_once(
            sibling.id().parse().unwrap(),
            [5; 32],
            first_member(&cell, mailbox),
            cell.clock.unix(),
        )
        .await;
    assert!(matches!(
        result,
        Err(StoreError::Refused(refusal::SIGNATURE))
    ));
    let groups: i64 = db(&cell)
        .query_row("SELECT count(*) FROM groups", [], |row| row.get(0))
        .unwrap();
    assert_eq!(groups, 0);
}

fn first_member(cell: &TestCell, mailbox_id: i64) -> FirstMember {
    FirstMember {
        group_id: GroupId::new(&cell.host).unwrap(),
        token_hash: [7; 32],
        member_ref: key_package_ref(b"fenced creator", &cell.host),
        mailbox_id,
    }
}

fn mailbox_of(cell: &TestCell, device: &TestClient) -> i64 {
    db(cell)
        .query_row(
            "SELECT mailbox_id FROM mailboxes WHERE device_id = ?1",
            [device.id()],
            |row| row.get(0),
        )
        .unwrap()
}

#[tokio::test]
async fn a_credential_that_ended_while_waiting_creates_nothing() {
    let cell = TestCell::start().await;
    let owner = TestClient::new_account(&cell).await;
    let sibling = owner.add_device(&cell).await;
    let mailbox = mailbox_of(&cell, &sibling);
    let now = cell.clock.unix();
    let writer = rusqlite::Connection::open(&cell.state.config.db).unwrap();
    let sql = "UPDATE devices SET not_after = ?1 WHERE device_id = ?2";
    writer
        .execute(sql, rusqlite::params![now, sibling.id()])
        .unwrap();
    let device: flare_server::address::DeviceId = sibling.id().parse().unwrap();
    let store = &cell.state.store;
    let ended = store
        .group_create_once(device.clone(), [6; 32], first_member(&cell, mailbox), now)
        .await;
    assert!(matches!(
        ended,
        Err(StoreError::Refused(refusal::SIGNATURE))
    ));
    let before_its_end = store
        .group_create_once(device, [6; 32], first_member(&cell, mailbox), now - 1)
        .await;
    assert!(before_its_end.is_ok());
}

#[tokio::test]
async fn the_ledger_names_neither_the_device_nor_its_key_and_ids_are_the_cells() {
    let cell = TestCell::start().await;
    let creator = TestClient::new_account(&cell).await;
    let key = [9; 32];
    let created = creator
        .signed(&cell, Method::PUT, &create_path(&key), Some(body(&cell)))
        .await;
    assert_eq!(created.status, StatusCode::CREATED);
    let group_id = created.json()["group_id"].as_str().unwrap().to_owned();
    assert!(group_id.ends_with(&format!("@{}", cell.host)));

    let conn = db(&cell);
    let columns: Vec<String> = conn
        .prepare("SELECT name FROM pragma_table_info('group_creations') ORDER BY cid")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(columns, ["creation_tag", "body_digest", "group_id"]);
    let tag: Vec<u8> = conn
        .query_row("SELECT creation_tag FROM group_creations", [], |row| {
            row.get(0)
        })
        .unwrap();
    let mut expected = Sha256::new();
    expected.update(b"flare group creation v1\0");
    expected.update(creator.id().as_bytes());
    expected.update([0]);
    expected.update(key);
    assert_eq!(tag, expected.finalize().to_vec());

    // The service makes the id from the cell's host, as `create` does;
    // the store keeps the id it is given, not one made from the device.
    let mailbox = mailbox_of(&cell, &creator);
    let mut group = first_member(&cell, mailbox);
    group.group_id = GroupId::new("elsewhere.test").unwrap();
    let wanted = group.group_id.to_string();
    let made = cell
        .state
        .store
        .group_create_once(
            creator.id().parse().unwrap(),
            [10; 32],
            group,
            cell.clock.unix(),
        )
        .await
        .unwrap();
    assert!(matches!(made, GroupCreation::First(id) if id == wanted));
}

#[tokio::test]
async fn a_creators_reference_must_be_canonical() {
    let cell = TestCell::start().await;
    let creator = TestClient::new_account(&cell).await;
    let canonical = key_package_ref(b"creator", &cell.host);
    let local = canonical.split_once('@').unwrap().0;
    let noncanonical = format!("{}B@{}", &local[..42], cell.host);
    let short = format!("{}@{}", &local[..42], cell.host);
    for member_ref in [format!("x@{}", cell.host), noncanonical, short] {
        let body = json!({"delivery_token_hash": token_hash(&[7; 32]), "member_ref": member_ref});
        for (method, path) in [
            (Method::POST, "/v1/groups".to_owned()),
            (Method::PUT, create_path(&[11; 32])),
        ] {
            let answer = creator
                .signed(&cell, method, &path, Some(body.clone()))
                .await;
            refused(&answer, StatusCode::UNPROCESSABLE_ENTITY, "member_ref");
        }
    }
}
