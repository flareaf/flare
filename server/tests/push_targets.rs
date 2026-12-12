//! What a push target may be, and the providers' health
//! (docs/guidelines/push.md P1 to P6; docs/guidelines/observability.md O5):
//! a device registers for itself alone, a provider the cell is not set up
//! for and a target it will not send to are refused with one code each, a
//! UnifiedPush target is checked again at send time and sent only to the
//! address checked, a provider's key file is its owner's alone, and a
//! failing APNs or FCM is `push` in `degraded`, and a refused provider
//! leaves the database as it was.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::fs;
use std::net::IpAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use axum::http::{Method, StatusCode};
use flare_server::config::Config;
use flare_server::push::Wake;
use flare_server::push::unifiedpush::{public_address, send_to};
use flare_server::state::{AppState, Clock};
use flare_server::store::migrate::MIGRATIONS;
use flare_server::store::push::Provider;
use rusqlite::Connection;
use serde_json::{Value, json};
use support::agent::pair_agent;
use support::client::TestClient;
use support::push_stub::{self, PushStub, register, register_for, wake};
use support::server::db;
use support::{TestCell, degraded, refused, stream};

fn targets(cell: &TestCell) -> i64 {
    let sql = "SELECT COUNT(*) FROM push_targets";
    db(cell).query_row(sql, [], |row| row.get(0)).unwrap()
}

#[tokio::test]
async fn register_for_another_device_is_403() {
    let cell = TestCell::start().await;
    let (ana, ben) = (
        TestClient::new_account(&cell).await,
        TestClient::new_account(&cell).await,
    );
    let target = "https://push.test/x";
    let answer = register_for(&cell, &ana, ben.id(), "unifiedpush", target).await;
    refused(&answer, StatusCode::FORBIDDEN, "not_your_device");
    let path = format!("/v1/devices/{}/push", ben.id());
    let answer = ana.signed(&cell, Method::DELETE, &path, None).await;
    refused(&answer, StatusCode::FORBIDDEN, "not_your_device");
}

#[tokio::test]
async fn register_by_an_agent_is_403() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let agent = pair_agent(&cell, &sponsor, 30).await;
    let answer = register(&cell, &agent.client, "unifiedpush", "https://push.test/x").await;
    refused(&answer, StatusCode::FORBIDDEN, "agents_may_not");
}

#[tokio::test]
async fn unconfigured_provider_is_422() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    for provider in ["apns", "fcm"] {
        let answer = register(&cell, &client, provider, "ab").await;
        refused(
            &answer,
            StatusCode::UNPROCESSABLE_ENTITY,
            "push_provider_not_set_up",
        );
    }
    assert_eq!(targets(&cell), 0);
}

#[tokio::test]
async fn http_unifiedpush_target_is_422_unless_allowed() {
    let stub = PushStub::start().await;
    let strict = push_stub::start_with_push(&stub, false).await;
    let client = TestClient::new_account(&strict).await;
    let answer = register(&strict, &client, "unifiedpush", &stub.up("x")).await;
    refused(
        &answer,
        StatusCode::UNPROCESSABLE_ENTITY,
        "push_target_invalid",
    );
    let open = push_stub::start_with_push(&stub, true).await;
    let client = TestClient::new_account(&open).await;
    let answer = register(&open, &client, "unifiedpush", &stub.up("x")).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn loopback_unifiedpush_target_is_422() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let mut details = Vec::new();
    for host in [
        "127.0.0.1",
        "[::1]",
        "localhost",
        "10.0.0.1",
        "100.64.0.1",
        "169.254.169.254",
        "[fd00::1]",
        "[::7f00:1]",
        "[2002:7f00:1::1]",
    ] {
        let target = format!("https://{host}/up/x");
        let answer = register(&cell, &client, "unifiedpush", &target).await;
        refused(
            &answer,
            StatusCode::UNPROCESSABLE_ENTITY,
            "push_target_invalid",
        );
        details.push(answer.json()["detail"].clone());
    }
    assert!(details.iter().all(|detail| *detail == details[0]));
    assert_eq!(targets(&cell), 0);
}

#[tokio::test]
async fn loopback_unifiedpush_target_is_allowed_with_the_setting() {
    let stub = PushStub::start().await;
    let cell = push_stub::start_with_push(&stub, true).await;
    let client = TestClient::new_account(&cell).await;
    let answer = register(&cell, &client, "unifiedpush", &stub.up("mine")).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    let mailbox_id = client.mailbox_id(&cell).await;
    stream::queue(&cell, mailbox_id, b"hi").await;
    let seen = stub.wait_for("/up/mine", 1).await;
    assert_eq!(seen.len(), 1);
    assert_eq!(&seen[0].body[..], b"wake");
}

#[tokio::test]
async fn send_uses_the_checked_address() {
    let stub = PushStub::start().await;
    let target = format!("http://push.invalid:{}/up/pinned", stub.addr.port());
    send_to(stub.addr, &target).await.unwrap();
    let seen = stub.seen("/up/pinned");
    assert_eq!(seen.len(), 1);
    let host = format!("push.invalid:{}", stub.addr.port());
    assert_eq!(seen[0].headers["host"], host.as_str());
}

#[tokio::test]
async fn private_target_is_not_called_at_send_time() {
    let stub = PushStub::start().await;
    let cell = push_stub::start_with_push(&stub, false).await;
    let client = TestClient::new_account(&cell).await;
    let set =
        cell.state
            .store
            .push_set(client.id().to_owned(), Provider::UnifiedPush, stub.up("p"));
    set.await.unwrap();
    let mailbox_id = client.mailbox_id(&cell).await;
    assert_eq!(wake(&cell, mailbox_id).await, Wake::Failed);
    assert!(stub.seen("/").is_empty());
    assert_eq!(targets(&cell), 1);
}

#[test]
fn public_address_rule_is_an_allow_list() {
    let private = [
        "127.0.0.1",
        "10.1.2.3",
        "172.16.0.1",
        "192.168.1.1",
        "100.64.0.1",
        "169.254.169.254",
        "0.1.2.3",
        "0.0.0.0",
        "192.0.0.8",
        "192.0.2.1",
        "198.51.100.1",
        "203.0.113.1",
        "192.88.99.1",
        "198.18.0.1",
        "224.0.0.1",
        "240.0.0.1",
        "255.255.255.255",
        "::1",
        "::",
        "fe80::1",
        "fd00::1",
        "fec0::1",
        "ff02::1",
        "::7f00:1",
        "::a00:1",
        "::ffff:0:7f00:1",
        "::ffff:127.0.0.1",
        "::ffff:10.0.0.1",
        "64:ff9b::a00:1",
        "64:ff9b::5db8:d822",
        "2001::1",
        "2001:0:5db8:d822::1",
        "2001:db8::1",
        "2002:7f00:1::1",
        "2002:5db8:d822::1",
        "4000::1",
    ];
    for address in private {
        let ip: IpAddr = address.parse().unwrap();
        assert!(!public_address(ip), "{address}");
    }
    for address in [
        "93.184.216.34",
        "2606:4700::1111",
        "2001:4860::8888",
        "::ffff:93.184.216.34",
    ] {
        let ip: IpAddr = address.parse().unwrap();
        assert!(public_address(ip), "{address}");
    }
}

/// What `AppState::open` says of `settings`, the stub's push settings
/// and a cell's own.
fn open_error(stub: &PushStub, dir: &Path) -> String {
    let at = |name: &str| dir.join(name).display().to_string();
    let mut settings = stub.settings(false);
    settings.extend([
        ("FLARE_DB", at("flare.db")),
        ("FLARE_CELL_KEY", at("cell.key")),
        ("FLARE_UPLOAD_DIR", at("uploads")),
        ("FLARE_BLOBS", format!("file://{}", at("blobs"))),
    ]);
    let config = Config::from_lookup(|name| {
        let found = settings.iter().find(|(key, _)| *key == name);
        found.map(|(_, value)| value.clone())
    });
    let Err(error) = AppState::open(config.unwrap(), Clock::system()) else {
        panic!("the cell started");
    };
    error.to_string()
}

#[tokio::test]
async fn a_push_key_others_can_read_stops_the_start() {
    let stub = PushStub::start().await;
    fs::set_permissions(stub.apns_key(), fs::Permissions::from_mode(0o644)).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let error = open_error(&stub, dir.path());
    assert!(error.starts_with("FLARE_APNS_KEY:"), "{error}");
}

#[tokio::test]
async fn a_service_account_its_group_can_read_stops_the_start() {
    let stub = PushStub::start().await;
    fs::set_permissions(stub.fcm_account(), fs::Permissions::from_mode(0o640)).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let error = open_error(&stub, dir.path());
    assert!(error.starts_with("FLARE_FCM_SERVICE_ACCOUNT"), "{error}");
}

#[tokio::test]
async fn a_service_account_granting_over_http_stops_the_start() {
    let stub = PushStub::start().await;
    stub.write_account("http://example.test/token");
    let dir = tempfile::tempdir().unwrap();
    let error = open_error(&stub, dir.path());
    assert!(error.starts_with("FLARE_FCM_SERVICE_ACCOUNT"), "{error}");
}

#[tokio::test]
async fn a_refused_provider_leaves_an_older_database_as_it_was() {
    let stub = PushStub::start().await;
    fs::set_permissions(stub.apns_key(), fs::Permissions::from_mode(0o644)).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("flare.db");
    let raw = Connection::open(&db).unwrap();
    for (_name, sql) in &MIGRATIONS[..6] {
        raw.execute_batch(sql).unwrap();
    }
    raw.pragma_update(None, "user_version", 6).unwrap();
    drop(raw);

    let error = open_error(&stub, dir.path());
    assert!(error.starts_with("FLARE_APNS_KEY:"), "{error}");
    let version: i64 = Connection::open(&db)
        .unwrap()
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 6);
    assert!(!dir.path().join("cell.key").exists());
}

#[tokio::test]
async fn a_refused_provider_on_a_first_start_makes_nothing() {
    let stub = PushStub::start().await;
    fs::set_permissions(stub.apns_key(), fs::Permissions::from_mode(0o644)).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let error = open_error(&stub, dir.path());
    assert!(error.starts_with("FLARE_APNS_KEY:"), "{error}");
    assert!(!dir.path().join("flare.db").exists());
    assert!(!dir.path().join("cell.key").exists());
}

#[tokio::test]
async fn a_failing_provider_is_degraded_until_a_wake_succeeds() {
    let stub = PushStub::start().await;
    let cell = push_stub::start_with_push(&stub, true).await;
    let apns = TestClient::new_account(&cell).await;
    let answer = register(&cell, &apns, "apns", "feed").await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    let mailbox_id = apns.mailbox_id(&cell).await;
    stub.answer("apns", 500, "");
    assert_eq!(wake(&cell, mailbox_id).await, Wake::Failed);
    assert_eq!(degraded(&cell).await, json!(["push"]));
    stub.heal("apns");
    cell.advance(31);
    assert_eq!(wake(&cell, mailbox_id).await, Wake::Sent);
    assert_eq!(degraded(&cell).await, Value::Null);

    let up = TestClient::new_account(&cell).await;
    let answer = register(&cell, &up, "unifiedpush", &stub.up("down")).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    stub.answer("up", 500, "");
    let mailbox_id = up.mailbox_id(&cell).await;
    assert_eq!(wake(&cell, mailbox_id).await, Wake::Failed);
    assert_eq!(degraded(&cell).await, Value::Null);
}
