//! Deleting an account (docs/guidelines/keys.md K2, K5, K7;
//! docs/guidelines/release.md R5): removing the last live device of an
//! account deletes every row it has in the same transaction, tombstones
//! its keys so they are never registered again, and keeps the key log's
//! hashes while its leaves forget the key; a second device, or a live
//! agent, keeps the account.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::http::{Method, StatusCode};
use flare_server::auth::tokens::sha256;
use flare_server::keylog::log::SETTLE_SECS;
use flare_server::keylog::tree::Hash;
use flare_server::store::handles::HOLD_SECS;
use flare_server::sweeper::run_once;
use rusqlite::ToSql;
use serde_json::json;
use support::agent::pair_agent;
use support::client::{TestClient, b64url, random_bytes};
use support::group::{TestGroup, claimed_refs, welcome};
use support::keylog::{bytes, directory_key, fold, from_wire, get, take_handle, verify_head};
use support::server::{db, message};
use support::{TestCell, refused};

/// How many rows of `table` match `condition`, with `value` as its `?1`
/// when it has one.
fn rows(cell: &TestCell, table: &str, condition: &str, value: &dyn ToSql) -> i64 {
    let sql = format!("SELECT COUNT(*) FROM {table} WHERE {condition}");
    let conn = db(cell);
    let count = |row: &rusqlite::Row<'_>| row.get(0);
    if condition.contains("?1") {
        conn.query_row(&sql, [value], count).unwrap()
    } else {
        conn.query_row(&sql, [], count).unwrap()
    }
}

/// The settled log's leaf hashes, checked against a head the directory
/// signed.
async fn verified_leaves(cell: &TestCell) -> Vec<Hash> {
    let page = get(cell, "/v1/key-log/leaves?start=0").await;
    assert_eq!(page.status, StatusCode::OK);
    let page = page.json();
    let key = directory_key(cell).await;
    let (size, root, _) = verify_head(&page["head"], &key, None).unwrap();
    let leaves = page["leaves"].as_array().unwrap().iter();
    let hashes: Vec<Hash> = leaves
        .map(|wire| from_wire(&bytes(wire)).unwrap().hash())
        .collect();
    assert_eq!(hashes.len() as u64, size);
    assert_eq!(fold(0, Vec::new(), &hashes), root);
    hashes
}

async fn remove(cell: &TestCell, by: &TestClient, device: &TestClient) -> StatusCode {
    let path = format!("/v1/devices/{}", device.id());
    by.signed(cell, Method::DELETE, &path, None).await.status
}

#[tokio::test]
async fn deleting_the_last_device_purges_the_account() {
    let cell = TestCell::start().await;
    let ana = TestClient::new_account(&cell).await;
    let ben = TestClient::new_account(&cell).await;
    let identity = ana.identity.verifying_key().to_bytes();
    // Something of every kind the account can have.
    assert_eq!(
        take_handle(&cell, &ana, "ana_gone").await.status,
        StatusCode::OK
    );
    ana.invite(&cell).await;
    let slot = format!("/v1/contact-reach/{}", b64url(&[7; 32]));
    let mint = json!({"action": "mint", "generation": 0, "selector": "reach_one",
                      "secret_hash": b64url(&sha256(b"secret"))});
    let minted = ana.signed(&cell, Method::PUT, &slot, Some(mint)).await;
    assert_eq!(minted.status, StatusCode::OK, "{:?}", minted.body);
    let ended = ana.store_agent(&cell, Some(cell.clock.unix() - 1)).await;
    let mut group = TestGroup::create(&cell, &ben).await;
    let refs = claimed_refs(&cell, &ana).await;
    let welcomes = vec![welcome(&refs, &random_bytes(64))];
    assert_eq!(
        group.commit(&cell, welcomes, &[]).await.status,
        StatusCode::OK
    );
    ana.publish_key_packages(&cell, 2).await;
    let sent = cell.send(message(&group, b"for ana")).await;
    assert_eq!(sent.status, StatusCode::ACCEPTED);
    let mailbox_id = ana.mailbox_id(&cell).await;
    {
        let conn = rusqlite::Connection::open(&cell.state.config.db).unwrap();
        let sql = "INSERT INTO push_targets (device_id, provider, target) VALUES (?1, 'apns', 't')";
        conn.execute(sql, [ana.id()]).unwrap();
    }
    cell.advance(SETTLE_SECS);
    let before = verified_leaves(&cell).await;
    let proof = get(
        &cell,
        &format!("/v1/key-log/accounts/{}", b64url(&identity)),
    )
    .await;
    assert_eq!(proof.status, StatusCode::OK);
    // Each of them is there before, so each empty table below is the purge.
    for (table, condition) in [
        ("accounts", "identity_key = ?1"),
        ("homes", "identity_key = ?1"),
        ("devices", "identity_key = ?1"),
        ("contact_tokens", "identity_key = ?1"),
        ("contact_reach", "identity_key = ?1"),
        ("contact_reach_usage", "identity_key = ?1"),
        ("handles", "identity_key = ?1"),
        ("log_leaves", "identity_key = ?1"),
    ] {
        assert!(rows(&cell, table, condition, &identity) > 0, "{table}");
    }
    for table in ["key_packages", "push_targets"] {
        assert!(
            rows(&cell, table, "device_id = ?1", &ana.id()) > 0,
            "{table}"
        );
    }
    for table in ["mailbox_items", "group_members"] {
        assert!(
            rows(&cell, table, "mailbox_id = ?1", &mailbox_id) > 0,
            "{table}"
        );
    }

    assert_eq!(remove(&cell, &ana, &ana).await, StatusCode::NO_CONTENT);

    let key = &identity;
    for table in [
        "accounts",
        "homes",
        "devices",
        "contact_tokens",
        "contact_reach",
        "contact_reach_usage",
        "handles",
        "handles_freed",
        "suspensions",
        "log_leaves",
    ] {
        assert_eq!(rows(&cell, table, "identity_key = ?1", key), 0, "{table}");
    }
    assert_eq!(rows(&cell, "agents", "sponsor_identity = ?1", key), 0);
    for (table, column) in [
        ("mailboxes", "device_id"),
        ("key_packages", "device_id"),
        ("push_targets", "device_id"),
    ] {
        for device in [ana.id(), ended.id()] {
            let condition = format!("{column} = ?1");
            assert_eq!(rows(&cell, table, &condition, &device), 0, "{table}");
        }
    }
    for table in ["mailbox_items", "group_members", "handed_members"] {
        let condition = "mailbox_id = ?1";
        assert_eq!(rows(&cell, table, condition, &mailbox_id), 0, "{table}");
    }
    // Only the hashes of its keys stay, and the handle is held for nobody.
    for public in [identity, ana.device_key(), ended.device_key()] {
        let hash = sha256(&public);
        assert_eq!(rows(&cell, "key_tombstones", "key_hash = ?1", &hash), 1);
    }
    let held = "handle = ?1 AND identity_key IS NULL";
    assert_eq!(rows(&cell, "handles_freed", held, &"ana_gone"), 1);
    // Every leaf keeps its hash, and the log still verifies; the account
    // and its handle are found for nobody.
    cell.advance(SETTLE_SECS);
    let after = verified_leaves(&cell).await;
    assert_eq!(after[..before.len()], before[..]);
    let proof = get(
        &cell,
        &format!("/v1/key-log/accounts/{}", b64url(&identity)),
    )
    .await;
    refused(&proof, StatusCode::NOT_FOUND, "no_such_account");
    let lookup = get(&cell, "/v1/handles/ana_gone").await;
    assert_eq!(lookup.status, StatusCode::NOT_FOUND);
    // The group goes on without the account: a send, and the commit that
    // removes its member rows.
    let sent = cell.send(message(&group, b"after")).await;
    assert_eq!(sent.status, StatusCode::ACCEPTED);
    assert_eq!(group.remove(&cell, &refs).await.status, StatusCode::OK);
}

#[tokio::test]
async fn a_purged_key_is_refused_when_registered_again() {
    let cell = TestCell::start().await;
    let ana = TestClient::new_account(&cell).await;
    assert_eq!(remove(&cell, &ana, &ana).await, StatusCode::NO_CONTENT);
    // The same keys, the same identity with a new device, and the old
    // device under a new identity: each is a removed key's refusal.
    let again = ana
        .register(&cell, "/v1/accounts", &ana.account_body())
        .await;
    refused(&again, StatusCode::CONFLICT, "account_or_device_exists");
    let new_device = TestClient {
        identity: ana.identity.clone(),
        ..TestClient::generate()
    };
    let body = new_device.account_body();
    let made = new_device.register(&cell, "/v1/accounts", &body).await;
    refused(&made, StatusCode::CONFLICT, "account_or_device_exists");
    let added = new_device
        .register(&cell, "/v1/devices", &new_device.device_body())
        .await;
    refused(&added, StatusCode::UNPROCESSABLE_ENTITY, "credential");
    let new_identity = TestClient {
        device: ana.device.clone(),
        ..TestClient::generate()
    };
    let body = new_identity.account_body();
    let made = new_identity.register(&cell, "/v1/accounts", &body).await;
    refused(&made, StatusCode::CONFLICT, "account_or_device_exists");
}

#[tokio::test]
async fn removing_one_of_two_devices_does_not_purge() {
    let cell = TestCell::start().await;
    let ana = TestClient::new_account(&cell).await;
    let second = ana.add_device(&cell).await;
    let identity = ana.identity.verifying_key().to_bytes();
    assert_eq!(remove(&cell, &ana, &second).await, StatusCode::NO_CONTENT);
    assert_eq!(rows(&cell, "accounts", "identity_key = ?1", &identity), 1);
    assert_eq!(rows(&cell, "key_tombstones", "true", &0), 0);
    let listed = ana.signed(&cell, Method::GET, "/v1/devices", None).await;
    assert_eq!(listed.status, StatusCode::OK);
    cell.advance(SETTLE_SECS);
    let proof = get(
        &cell,
        &format!("/v1/key-log/accounts/{}", b64url(&identity)),
    )
    .await;
    assert_eq!(proof.status, StatusCode::OK);
}

#[tokio::test]
async fn a_live_agent_keeps_the_account_until_it_is_revoked() {
    let cell = TestCell::start().await;
    let ana = TestClient::new_account(&cell).await;
    let identity = ana.identity.verifying_key().to_bytes();
    let agent = pair_agent(&cell, &ana, 30).await;
    assert_eq!(remove(&cell, &ana, &ana).await, StatusCode::NO_CONTENT);
    assert_eq!(rows(&cell, "accounts", "identity_key = ?1", &identity), 1);
    let target = agent.agent_id.clone();
    let revoked = flare_server::service::admin::revoke_agent(&cell.state, &target).await;
    assert_eq!(revoked.unwrap(), "revoked");
    assert_eq!(rows(&cell, "accounts", "identity_key = ?1", &identity), 0);
    assert_eq!(rows(&cell, "devices", "identity_key = ?1", &identity), 0);
}

#[tokio::test]
async fn a_purged_handle_is_held_for_nobody_for_30_days() {
    let cell = TestCell::start().await;
    let ana = TestClient::new_account(&cell).await;
    let ben = TestClient::new_account(&cell).await;
    assert_eq!(
        take_handle(&cell, &ana, "held_name").await.status,
        StatusCode::OK
    );
    assert_eq!(remove(&cell, &ana, &ana).await, StatusCode::NO_CONTENT);
    let taken = take_handle(&cell, &ben, "held_name").await;
    refused(&taken, StatusCode::CONFLICT, "handle_taken");
    cell.advance(HOLD_SECS);
    run_once(&cell.state).await;
    assert_eq!(rows(&cell, "handles_freed", "true", &0), 0);
    assert_eq!(
        take_handle(&cell, &ben, "held_name").await.status,
        StatusCode::OK
    );
}
