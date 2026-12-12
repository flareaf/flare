//! Members on another cell (docs/guidelines/delivery.md D12, D20;
//! cells.md C9, C11; decision 34): the home checks a remote device's reads
//! by the address its cell reported, a device its cell removed is released
//! and lets the group end, and a commit's removal releases the member on
//! its cell. The group is homed on cell 0; Ben is on cell 1.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use flare_server::address::GroupId;
use serde_json::{Value, json};
use support::TestCell;
use support::client::{TestClient, b64url, random_bytes};
use support::group::TestGroup;
use support::server::{HOSTS, TestServer, db, handed, member_row, message, outbox};

const LENGTH: usize = 80;

/// A blob of the group, uploaded whole on `cell` with the group's token:
/// its id and its bytes.
async fn upload(cell: &TestCell, group: &TestGroup) -> (String, Vec<u8>) {
    let start = Request::post("/v1/blobs")
        .header(header::AUTHORIZATION, format!("Bearer {}", group.bearer()))
        .header("flare-group", &group.group_id)
        .header("upload-length", LENGTH.to_string())
        .header("upload-complete", "?0");
    let started = cell.send(start.body(Body::empty()).unwrap()).await;
    assert_eq!(started.status, StatusCode::CREATED, "{:?}", started.body);
    let upload = started.json();
    let upload_id = upload["upload_id"].as_str().unwrap();
    let bytes = random_bytes(LENGTH);
    let piece = Request::patch(format!("/v1/uploads/{upload_id}"))
        .header("upload-offset", "0")
        .header(header::CONTENT_TYPE, "application/partial-upload");
    let patched = cell
        .send(piece.body(Body::from(bytes.clone())).unwrap())
        .await;
    assert_eq!(patched.status, StatusCode::NO_CONTENT);
    (upload["blob_id"].as_str().unwrap().to_owned(), bytes)
}

/// How many devices read the blob to its end, on its home.
fn reads(cell: &TestCell, blob_id: &str) -> i64 {
    let sql = "SELECT reads FROM blobs WHERE blob_id = ?1";
    db(cell)
        .query_row(sql, [blob_id], |row| row.get(0))
        .unwrap()
}

/// The read count once it is not 0, waited for in 10 ms steps for at most
/// 5 s: through a forward, the reader has the whole body by its length
/// before the home's feed writes the count.
async fn reads_once_counted(cell: &TestCell, blob_id: &str) -> i64 {
    let counted = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            match reads(cell, blob_id) {
                0 => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
                count => return count,
            }
        }
    });
    counted.await.expect("the read counted within 5 s")
}

async fn remove_device(cell: &TestCell, client: &TestClient) {
    let path = format!("/v1/devices/{}", client.id());
    let removed = client.signed(cell, Method::DELETE, &path, None).await;
    assert_eq!(removed.status, StatusCode::NO_CONTENT, "{:?}", removed.body);
}

fn message_lines(lines: &[Value]) -> usize {
    lines
        .iter()
        .filter(|line| line["kind"] == "message")
        .count()
}

#[tokio::test]
async fn a_member_device_reads_a_blob_on_the_other_cell_with_its_signature() {
    let server = TestServer::start_pair().await;
    let pair = server.pair_in_group().await;
    let row = member_row(&server.cells[0], &pair.group.group_id, &pair.ben_refs[0]).unwrap();
    assert_eq!(row.1.as_deref(), Some(pair.ben.id()));
    let (blob_id, bytes) = upload(&server.cells[0], &pair.group).await;
    let path = format!("/v1/blobs/{blob_id}");
    let read = pair
        .ben
        .signed(&server.cells[1], Method::GET, &path, None)
        .await;
    assert_eq!(read.status, StatusCode::OK, "{:?}", read.body);
    assert_eq!(read.body.as_ref(), bytes.as_slice());
    assert_eq!(reads_once_counted(&server.cells[0], &blob_id).await, 1);
    server.stop().await;
}

#[tokio::test]
async fn a_device_with_no_member_row_reads_nothing() {
    let server = TestServer::start_pair().await;
    let pair = server.pair_in_group().await;
    let other = pair.ben.add_device(&server.cells[1]).await;
    let (blob_id, _) = upload(&server.cells[0], &pair.group).await;
    let path = format!("/v1/blobs/{blob_id}");
    let read = other
        .signed(&server.cells[1], Method::GET, &path, None)
        .await;
    assert_eq!(read.status, StatusCode::NOT_FOUND);
    assert_eq!(reads(&server.cells[0], &blob_id), 0);
    server.stop().await;
}

#[tokio::test]
async fn a_removed_device_is_released_and_the_group_can_end() {
    let server = TestServer::start_pair().await;
    let pair = server.pair_in_group().await;
    let group_id = &pair.group.group_id;
    remove_device(&server.cells[1], &pair.ben).await;
    assert!(handed(&server.cells[1], group_id).is_empty());
    server.settle().await;
    let row = member_row(&server.cells[0], group_id, &pair.ben_refs[0]).unwrap();
    assert!(row.2.is_some());
    let sent = server.cells[0].send(message(&pair.group, b"after")).await;
    assert_eq!(sent.status, StatusCode::ACCEPTED);
    assert!(outbox(&server.cells[0]).is_empty());
    remove_device(&server.cells[0], &pair.ana).await;
    server.advance(31 * 86_400);
    flare_server::sweeper::run_once(&server.cells[0].state).await;
    let id: GroupId = group_id.parse().unwrap();
    let left = server.cells[0].state.store.group_get(id).await.unwrap();
    assert!(left.is_none());
    server.stop().await;
}

#[tokio::test]
async fn a_commit_that_removes_a_remote_member_releases_it_on_its_cell() {
    let server = TestServer::start_pair().await;
    let mut pair = server.pair_in_group().await;
    let group_id = pair.group.group_id.clone();
    assert_eq!(handed(&server.cells[1], &group_id), pair.ben_refs);
    let removed = pair.group.remove(&server.cells[0], &pair.ben_refs).await;
    assert_eq!(removed.status, StatusCode::OK);
    server.settle().await;
    assert!(handed(&server.cells[1], &group_id).is_empty());
    let item =
        json!({"member_refs": pair.ben_refs, "kind": "message", "ciphertext": b64url(b"late")});
    let body = json!({"group_id": group_id, "items": [item]});
    let request = Request::post("/v1/cells/handoffs")
        .header(header::CONTENT_TYPE, "application/json")
        .header("idempotency-key", b64url(&random_bytes(16)))
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let posted = server.cells[1]
        .send(server.sign_as(0, 1, request).await)
        .await;
    assert_eq!(posted.status, StatusCode::ACCEPTED);
    assert_eq!(posted.json(), json!({"members": []}));
    let lines = server.drain_mailbox(1, &pair.ben).await;
    assert_eq!(message_lines(&lines), 0);
    server.stop().await;
}

#[tokio::test]
async fn a_remote_member_keeps_its_group_for_the_grace_after_it_left() {
    let server = TestServer::start_pair().await;
    let pair = server.pair_in_group().await;
    let id: GroupId = pair.group.group_id.parse().unwrap();
    let store = &server.cells[0].state.store;
    remove_device(&server.cells[0], &pair.ana).await;
    server.advance(31 * 86_400);
    remove_device(&server.cells[1], &pair.ben).await;
    server.settle().await;
    flare_server::sweeper::run_once(&server.cells[0].state).await;
    assert!(store.group_get(id.clone()).await.unwrap().is_some());
    server.advance(31 * 86_400);
    flare_server::sweeper::run_once(&server.cells[0].state).await;
    assert!(store.group_get(id).await.unwrap().is_none());
    // The cell of its members is told they left, so it forgets the group.
    let rows = outbox(&server.cells[0]);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].peer_host, HOSTS[1]);
    let left = json!({"kind": "left", "member_refs": pair.ben_refs});
    assert_eq!(rows[0].body["notice"], left);
    server.stop().await;
}

#[tokio::test]
async fn a_peers_notice_about_a_member_of_the_home_changes_nothing() {
    let server = TestServer::start_pair().await;
    let pair = server.pair_in_group().await;
    let group_id = &pair.group.group_id;
    let sql = "SELECT member_ref FROM group_members WHERE group_id = ?1 AND cell_host IS NULL";
    let own: String = db(&server.cells[0])
        .query_row(sql, [group_id], |row| row.get(0))
        .unwrap();
    for kind in ["left", "agent_revoked"] {
        let notice = json!({"kind": kind, "member_refs": [own]});
        let body = json!({"group_id": group_id, "notice": notice});
        let request = Request::post("/v1/cells/handoffs")
            .header(header::CONTENT_TYPE, "application/json")
            .header("idempotency-key", b64url(&random_bytes(16)))
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let posted = server.cells[0]
            .send(server.sign_as(1, 0, request).await)
            .await;
        assert_eq!(posted.status, StatusCode::ACCEPTED, "{kind}");
    }
    let row = member_row(&server.cells[0], group_id, &own).unwrap();
    assert_eq!((row.2, row.3), (None, None));
    let sent = server.cells[0].send(message(&pair.group, b"still")).await;
    assert_eq!(sent.status, StatusCode::ACCEPTED);
    server.stop().await;
}

#[tokio::test]
async fn a_removal_notice_outlives_the_mailbox_ttl_until_it_lands() {
    let server = TestServer::start_pair().await;
    let mut pair = server.pair_in_group().await;
    let group_id = pair.group.group_id.clone();
    let removed = pair.group.remove(&server.cells[0], &pair.ben_refs).await;
    assert_eq!(removed.status, StatusCode::OK);
    // The member's cell is away past the mailbox TTL: the commit for it
    // expires, the `left` notice waits.
    server.advance(31 * 86_400);
    flare_server::sweeper::run_once(&server.cells[0].state).await;
    let rows = outbox(&server.cells[0]);
    assert_eq!(rows.len(), 1);
    let left = json!({"kind": "left", "member_refs": pair.ben_refs});
    assert_eq!(rows[0].body["notice"], left);
    assert_eq!(handed(&server.cells[1], &group_id), pair.ben_refs);
    server.settle().await;
    assert!(handed(&server.cells[1], &group_id).is_empty());
    server.stop().await;
}
