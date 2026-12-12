//! What ends a blob (docs/guidelines/delivery.md D11, D12, D13): reads of
//! its last byte by every device that was a member when it completed, but
//! the uploader; 30 days; 30 days whoever reads it on a server that keeps
//! files; a day for
//! an upload that never finished. The sweep deletes the bytes and keeps the
//! row 30 days more, so a late reader is told 410.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::path::PathBuf;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use flare_server::config::BlobLocation;
use flare_server::sweeper;
use support::client::{TestClient, random_bytes};
use support::group::{TestGroup, claimed_refs, welcome};
use support::{TestCell, TestResponse};

const HOUR: i64 = 3600;
const DAY: i64 = 24 * HOUR;

fn with_token(method: Method, path: &str, group: &TestGroup) -> axum::http::request::Builder {
    Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {}", group.bearer()))
        .header("flare-group", &group.group_id)
}

async fn start(cell: &TestCell, group: &TestGroup, length: u64) -> (String, String) {
    let request = with_token(Method::POST, "/v1/blobs", group)
        .header("upload-length", length.to_string())
        .header("upload-complete", "?0");
    let started = cell.send(request.body(Body::empty()).unwrap()).await;
    assert_eq!(started.status, StatusCode::CREATED);
    let upload = started.json();
    let text = |name: &str| upload[name].as_str().unwrap().to_owned();
    (text("upload_id"), text("blob_id"))
}

async fn patch(cell: &TestCell, upload_id: &str, at: usize, bytes: &[u8]) {
    let request =
        Request::patch(format!("/v1/uploads/{upload_id}")).header("upload-offset", at.to_string());
    let answer = cell
        .send(request.body(Body::from(bytes.to_vec())).unwrap())
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
}

/// A whole blob of 104 bytes in `group`.
async fn uploaded(cell: &TestCell, group: &TestGroup) -> String {
    let (upload_id, blob_id) = start(cell, group, 104).await;
    patch(cell, &upload_id, 0, &[4; 104]).await;
    blob_id
}

async fn read(
    cell: &TestCell,
    group: &TestGroup,
    method: Method,
    blob_id: &str,
    range: Option<&str>,
) -> TestResponse {
    let mut request = with_token(method, &format!("/v1/blobs/{blob_id}"), group);
    if let Some(range) = range {
        request = request.header(header::RANGE, range);
    }
    cell.send(request.body(Body::empty()).unwrap()).await
}

async fn get(cell: &TestCell, group: &TestGroup, blob_id: &str) -> StatusCode {
    read(cell, group, Method::GET, blob_id, None).await.status
}

/// A group of `devices` devices, each of its own account; the first made it.
async fn group_of(cell: &TestCell, devices: usize) -> TestGroup {
    let mut group = TestGroup::create(cell, &TestClient::new_account(cell).await).await;
    add(cell, &mut group, devices - 1).await;
    group
}

/// Commits `n` new accounts' devices into `group`.
async fn add(cell: &TestCell, group: &mut TestGroup, n: usize) -> Vec<TestClient> {
    let mut clients = Vec::new();
    let mut refs = Vec::new();
    for _ in 0..n {
        let client = TestClient::new_account(cell).await;
        refs.extend(claimed_refs(cell, &client).await);
        clients.push(client);
    }
    if !refs.is_empty() {
        let welcomes = vec![welcome(&refs, &random_bytes(32))];
        assert_eq!(
            group.commit(cell, welcomes, &[]).await.status,
            StatusCode::OK
        );
    }
    clients
}

/// Where the directory backend keeps a blob's bytes.
fn object(cell: &TestCell, blob_id: &str) -> PathBuf {
    let BlobLocation::File(dir) = &cell.state.config.blobs else {
        panic!("a test cell keeps blobs in a directory");
    };
    dir.join(blob_id.split('@').next().unwrap())
}

#[tokio::test]
async fn a_blob_read_by_every_member_is_gone() {
    let cell = TestCell::start().await;
    let mut group = group_of(&cell, 1).await;
    let readers = add(&cell, &mut group, 3).await;
    let blob_id = uploaded(&cell, &group).await;
    let short = signed(&cell, &readers[0], &blob_id, Method::GET, Some("bytes=0-9")).await;
    assert_eq!(short.status, StatusCode::PARTIAL_CONTENT);
    for reader in &readers {
        let head = signed(&cell, reader, &blob_id, Method::HEAD, None).await;
        assert_eq!(head.status, StatusCode::OK);
        assert!(head.body.is_empty());
        assert_eq!(
            signed(&cell, reader, &blob_id, Method::GET, None)
                .await
                .status,
            StatusCode::OK
        );
    }
    assert_eq!(get(&cell, &group, &blob_id).await, StatusCode::GONE);
    assert!(object(&cell, &blob_id).exists());
    sweeper::run_once(&cell.state).await;
    assert!(!object(&cell, &blob_id).exists());
    assert_eq!(get(&cell, &group, &blob_id).await, StatusCode::GONE);
}

#[tokio::test]
async fn readers_are_the_members_when_the_upload_completes() {
    let cell = TestCell::start().await;
    let mut group = group_of(&cell, 1).await;
    let readers = add(&cell, &mut group, 2).await;
    let blob_id = uploaded(&cell, &group).await;
    add(&cell, &mut group, 1).await;
    for reader in &readers {
        assert_eq!(
            signed(&cell, reader, &blob_id, Method::GET, None)
                .await
                .status,
            StatusCode::OK
        );
    }
    assert_eq!(get(&cell, &group, &blob_id).await, StatusCode::GONE);
}

#[tokio::test]
async fn a_blob_nobody_else_is_to_read_lives_30_days() {
    let cell = TestCell::start().await;
    let owner = TestClient::new_account(&cell).await;
    let group = TestGroup::create(&cell, &owner).await;
    let blob_id = uploaded(&cell, &group).await;
    for _ in 0..3 {
        assert_eq!(
            signed(&cell, &owner, &blob_id, Method::GET, None)
                .await
                .status,
            StatusCode::OK
        );
    }
    cell.advance(30 * DAY - HOUR);
    assert_eq!(get(&cell, &group, &blob_id).await, StatusCode::OK);
    cell.advance(HOUR);
    assert_eq!(get(&cell, &group, &blob_id).await, StatusCode::GONE);
}

#[tokio::test]
async fn a_relayed_blob_is_gone_after_30_days() {
    let cell = TestCell::start().await;
    let group = group_of(&cell, 2).await;
    let blob_id = uploaded(&cell, &group).await;
    cell.advance(30 * DAY - HOUR);
    assert_eq!(
        read(&cell, &group, Method::HEAD, &blob_id, None)
            .await
            .status,
        StatusCode::OK
    );
    cell.advance(HOUR);
    assert_eq!(get(&cell, &group, &blob_id).await, StatusCode::GONE);
    assert!(object(&cell, &blob_id).exists());
    sweeper::run_once(&cell.state).await;
    assert!(!object(&cell, &blob_id).exists());
    assert_eq!(get(&cell, &group, &blob_id).await, StatusCode::GONE);
    cell.advance(30 * DAY);
    sweeper::run_once(&cell.state).await;
    assert_eq!(get(&cell, &group, &blob_id).await, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_kept_blob_is_kept_30_days() {
    let keep = [("FLARE_BLOB_RETENTION", "keep".to_owned())];
    let cell = TestCell::start_with_settings("cell.test", &keep).await;
    let mut group = group_of(&cell, 1).await;
    let readers = add(&cell, &mut group, 1).await;
    let blob_id = uploaded(&cell, &group).await;
    for _ in 0..3 {
        assert_eq!(
            signed(&cell, &readers[0], &blob_id, Method::GET, None)
                .await
                .status,
            StatusCode::OK
        );
    }
    cell.advance(30 * DAY - 1);
    assert_eq!(get(&cell, &group, &blob_id).await, StatusCode::OK);
    cell.advance(1);
    assert_eq!(get(&cell, &group, &blob_id).await, StatusCode::GONE);
}

#[tokio::test]
async fn an_unfinished_upload_is_discarded_after_a_day() {
    let cell = TestCell::start().await;
    let group = group_of(&cell, 1).await;
    let (upload_id, blob_id) = start(&cell, &group, 104).await;
    patch(&cell, &upload_id, 0, &[2; 50]).await;
    let local = upload_id.split('@').next().unwrap();
    let staging = cell.state.config.upload_dir.join(local);
    assert!(staging.exists());
    cell.advance(DAY + 1);
    sweeper::run_once(&cell.state).await;
    assert!(!staging.exists());
    let head = Request::head(format!("/v1/uploads/{upload_id}"));
    let head = cell.send(head.body(Body::empty()).unwrap()).await;
    assert_eq!(head.status, StatusCode::NOT_FOUND);
    assert_eq!(get(&cell, &group, &blob_id).await, StatusCode::GONE);
}

async fn signed_request(
    cell: &TestCell,
    device: &TestClient,
    id: &str,
    method: Method,
    range: Option<&str>,
) -> Request<Body> {
    let nonce = device.nonce(cell).await;
    let signing = support::client::Signing {
        keyid: device.id(),
        nonce: &nonce,
        created: cell.clock.unix(),
    };
    let mut request = device.request(cell, method, &format!("/v1/blobs/{id}"), None, &signing);
    if let Some(range) = range {
        request
            .headers_mut()
            .insert(header::RANGE, range.parse().unwrap());
    }
    request
}

async fn signed(
    cell: &TestCell,
    device: &TestClient,
    id: &str,
    method: Method,
    range: Option<&str>,
) -> TestResponse {
    cell.send(signed_request(cell, device, id, method, range).await)
        .await
}

#[tokio::test]
async fn token_reads_never_count() {
    let cell = TestCell::start().await;
    let mut group = group_of(&cell, 1).await;
    let readers = add(&cell, &mut group, 1).await;
    let id = uploaded(&cell, &group).await;
    for _ in 0..3 {
        assert_eq!(get(&cell, &group, &id).await, StatusCode::OK);
    }
    assert_eq!(
        signed(&cell, &readers[0], &id, Method::GET, None)
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(get(&cell, &group, &id).await, StatusCode::GONE);
}

#[tokio::test]
async fn one_device_counts_once_and_two_devices_count_two() {
    let cell = TestCell::start().await;
    let mut group = group_of(&cell, 1).await;
    let readers = add(&cell, &mut group, 2).await;
    let id = uploaded(&cell, &group).await;
    assert_eq!(
        signed(&cell, &readers[0], &id, Method::GET, Some("bytes=-1"))
            .await
            .status,
        StatusCode::PARTIAL_CONTENT
    );
    assert_eq!(
        signed(&cell, &readers[0], &id, Method::GET, None)
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(get(&cell, &group, &id).await, StatusCode::OK);
    assert_eq!(
        signed(&cell, &readers[1], &id, Method::GET, None)
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(get(&cell, &group, &id).await, StatusCode::GONE);
}

#[tokio::test]
async fn a_queued_last_chunk_does_not_count_until_taken() {
    let cell = TestCell::start().await;
    let mut group = group_of(&cell, 1).await;
    let readers = add(&cell, &mut group, 1).await;
    let id = uploaded(&cell, &group).await;
    let request = signed_request(&cell, &readers[0], &id, Method::GET, None).await;
    let response = cell.call(request).await;
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    drop(response);
    assert_eq!(get(&cell, &group, &id).await, StatusCode::OK);
    assert_eq!(
        signed(&cell, &readers[0], &id, Method::GET, None)
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(get(&cell, &group, &id).await, StatusCode::GONE);
}

#[tokio::test]
async fn an_agents_token_read_does_not_count_but_its_signature_does() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let agent = support::agent::pair_agent(&cell, &sponsor, 30).await;
    let mut group = TestGroup::create(&cell, &sponsor).await;
    let reference = support::key_package_ref(&agent.key_packages[0], &cell.host);
    assert_eq!(
        group
            .commit(&cell, vec![welcome(&[reference], b"welcome")], &[])
            .await
            .status,
        StatusCode::OK
    );
    let id = uploaded(&cell, &group).await;
    for _ in 0..2 {
        let request = Request::get(format!("/v1/blobs/{id}"))
            .header("authorization", format!("Bearer {}", agent.token))
            .header("flare-group", &group.group_id)
            .body(Body::empty())
            .unwrap();
        assert_eq!(cell.send(request).await.status, StatusCode::OK);
    }
    assert_eq!(
        signed(&cell, &agent.client, &id, Method::GET, None)
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(get(&cell, &group, &id).await, StatusCode::GONE);
}
