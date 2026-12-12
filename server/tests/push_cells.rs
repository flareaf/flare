//! Wakes across cells (docs/guidelines/push.md P1 to P4;
//! docs/guidelines/cells.md C9 to C11): the cell that queues an item is
//! the cell that wakes, from its own `push_targets`; a target is
//! registered only on its device's own cell and never leaves it.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::time::Duration;

use axum::http::{Method, StatusCode};
use serde_json::json;
use support::TestCell;
use support::push_stub::{PushStub, register};
use support::server::{TestServer, db, message};
use support::stream;

async fn start() -> TestServer {
    TestServer::start_pair_with(&[("FLARE_PUSH_INSECURE_TARGETS", "1".into())]).await
}

fn row(cell: &TestCell, device_id: &str) -> Option<Option<i64>> {
    let sql = "SELECT last_wake_at FROM push_targets WHERE device_id = ?1";
    let found = db(cell).query_row(sql, [device_id], |row| row.get(0));
    found.ok()
}

fn rows(cell: &TestCell) -> i64 {
    let sql = "SELECT COUNT(*) FROM push_targets";
    db(cell).query_row(sql, [], |row| row.get(0)).unwrap()
}

#[tokio::test]
async fn an_item_handed_off_wakes_on_the_cell_that_holds_the_mailbox() {
    let stub = PushStub::start().await;
    let server = start().await;
    let pair = server.pair_in_group().await;
    let status = register(&server.cells[1], &pair.ben, "unifiedpush", &stub.up("ben")).await;
    assert_eq!(status.status, StatusCode::NO_CONTENT);
    let sent = server.cells[0].send(message(&pair.group, b"first")).await;
    assert_eq!(sent.status, StatusCode::ACCEPTED, "{:?}", sent.body);
    server.settle().await;
    let seen = stub.wait_for("/up/ben", 1).await;
    assert_eq!(seen.len(), 1);
    assert_eq!(&seen[0].body[..], b"wake");
    let first = row(&server.cells[1], pair.ben.id()).unwrap();
    assert!(first.is_some());

    server.advance(31);
    let ben_mailbox = pair.ben.mailbox_id(&server.cells[1]).await;
    let _body = stream::stream(&server.cells[1], &pair.ben, "").await;
    assert!(stream::open_turns(&server.cells[1], ben_mailbox, true).await);
    let sent = server.cells[0].send(message(&pair.group, b"second")).await;
    assert_eq!(sent.status, StatusCode::ACCEPTED);
    server.settle().await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(stub.seen("/up/ben").len(), 1);
    assert_eq!(row(&server.cells[1], pair.ben.id()).unwrap(), first);
}

#[tokio::test]
async fn a_member_on_the_home_cell_is_woken_by_the_home() {
    let stub = PushStub::start().await;
    let server = start().await;
    let pair = server.pair_in_group().await;
    let status = register(&server.cells[0], &pair.ana, "unifiedpush", &stub.up("ana")).await;
    assert_eq!(status.status, StatusCode::NO_CONTENT);
    let sent = server.cells[1]
        .send(message(&pair.group, b"from ben"))
        .await;
    assert_eq!(sent.status, StatusCode::ACCEPTED, "{:?}", sent.body);
    let seen = stub.wait_for("/up/ana", 1).await;
    assert_eq!(seen.len(), 1);
    assert_eq!(rows(&server.cells[1]), 0);
}

#[tokio::test]
async fn a_device_registers_only_on_its_own_cell() {
    let stub = PushStub::start().await;
    let server = start().await;
    let pair = server.pair_in_group().await;
    let path = format!("/v1/devices/{}/push", pair.ben.id());
    let body = json!({"provider": "unifiedpush", "target": stub.up("ben")});
    let elsewhere = pair
        .ben
        .signed(&server.cells[0], Method::PUT, &path, Some(body))
        .await;
    assert_eq!(
        elsewhere.status,
        StatusCode::UNAUTHORIZED,
        "{:?}",
        elsewhere.body
    );
    assert_eq!(elsewhere.json()["code"], "signature");
    assert_eq!(rows(&server.cells[0]), 0);
    let status = register(&server.cells[1], &pair.ben, "unifiedpush", &stub.up("ben")).await;
    assert_eq!(status.status, StatusCode::NO_CONTENT);
}
