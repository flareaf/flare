//! The pipelined read and who may read (docs/guidelines/delivery.md D11,
//! D12, D13): a read begins as soon as the upload has, is served what has
//! arrived and waits for the rest, ends when the upload stalls, stops or is
//! cancelled, and takes the group's current token, an agent's token for
//! the group, or the signature of a device with a member row.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use support::agent::pair_agent;
use support::client::{TestClient, random_bytes};
use support::group::{TestGroup, claimed_refs, welcome};
use support::{TestCell, TestResponse, key_package_ref};
use tokio::time::{Instant, timeout};

fn with_token(
    method: Method,
    path: &str,
    token: &str,
    group: &str,
) -> axum::http::request::Builder {
    Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header("flare-group", group)
}

async fn start(cell: &TestCell, group: &TestGroup, length: u64) -> (String, String) {
    let request = with_token(Method::POST, "/v1/blobs", &group.bearer(), &group.group_id)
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

fn read_request(group: &TestGroup, blob_id: &str, range: Option<&str>) -> Request<Body> {
    let path = format!("/v1/blobs/{blob_id}");
    let mut request = with_token(Method::GET, &path, &group.bearer(), &group.group_id);
    if let Some(range) = range {
        request = request.header(header::RANGE, range);
    }
    request.body(Body::empty()).unwrap()
}

/// The next `n` bytes of `body`, each wait bounded.
async fn take(body: &mut Body, n: usize) -> Vec<u8> {
    let mut got = Vec::new();
    while got.len() < n {
        let frame = timeout(Duration::from_secs(5), body.frame()).await;
        let frame = frame
            .expect("a chunk in time")
            .expect("more bytes")
            .expect("no error");
        if let Ok(data) = frame.into_data() {
            got.extend_from_slice(&data);
        }
    }
    got
}

/// Whether the body ends with an error once nothing more is in it.
async fn ends_with_an_error(body: &mut Body) -> bool {
    loop {
        match body.frame().await {
            Some(Ok(_)) => continue,
            Some(Err(_)) => return true,
            None => return false,
        }
    }
}

async fn group_of_one(cell: &TestCell) -> TestGroup {
    TestGroup::create(cell, &TestClient::new_account(cell).await).await
}

/// A GET of `path` signed by `client`'s device, no token and no group.
async fn client_read(cell: &TestCell, client: &TestClient, path: &str) -> TestResponse {
    client.signed(cell, Method::GET, path, None).await
}
#[tokio::test]
async fn a_download_of_an_uploading_blob_streams_as_pieces_arrive() {
    let cell = TestCell::start().await;
    let group = group_of_one(&cell).await;
    let bytes = random_bytes(1024);
    let (upload_id, blob_id) = start(&cell, &group, 1024).await;
    patch(&cell, &upload_id, 0, &bytes[..300]).await;
    let response = cell.call(read_request(&group, &blob_id, None)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_LENGTH], "1024");
    let mut body = response.into_body();
    let mut read = take(&mut body, 300).await;
    assert_eq!(read, &bytes[..300]);
    patch(&cell, &upload_id, 300, &bytes[300..700]).await;
    read.extend(take(&mut body, 400).await);
    patch(&cell, &upload_id, 700, &bytes[700..]).await;
    read.extend(body.collect().await.unwrap().to_bytes());
    assert_eq!(read, bytes);
}

#[tokio::test]
async fn a_range_inside_the_prefix_is_served_at_once_and_one_past_it_waits() {
    let cell = TestCell::start().await;
    let group = group_of_one(&cell).await;
    let bytes = random_bytes(1024);
    let (upload_id, blob_id) = start(&cell, &group, 1024).await;
    patch(&cell, &upload_id, 0, &bytes[..300]).await;
    let inside = cell
        .send(read_request(&group, &blob_id, Some("bytes=0-99")))
        .await;
    assert_eq!(inside.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(inside.body.as_ref(), &bytes[..100]);
    let past = cell
        .call(read_request(&group, &blob_id, Some("bytes=300-399")))
        .await;
    assert_eq!(past.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(past.headers()[header::CONTENT_RANGE], "bytes 300-399/1024");
    let mut body = past.into_body();
    assert!(
        timeout(Duration::from_millis(200), body.frame())
            .await
            .is_err()
    );
    patch(&cell, &upload_id, 300, &bytes[300..500]).await;
    assert_eq!(take(&mut body, 100).await, &bytes[300..400]);
}

#[tokio::test(start_paused = true)]
async fn a_read_waiting_on_a_stalled_upload_ends() {
    let cell = TestCell::start().await;
    let group = group_of_one(&cell).await;
    let (upload_id, blob_id) = start(&cell, &group, 1024).await;
    patch(&cell, &upload_id, 0, &[5; 300]).await;
    let mut body = cell
        .call(read_request(&group, &blob_id, None))
        .await
        .into_body();
    let waited = Instant::now();
    take(&mut body, 300).await;
    assert!(ends_with_an_error(&mut body).await);
    let elapsed = waited.elapsed();
    assert!(
        elapsed >= Duration::from_secs(60) && elapsed < Duration::from_secs(61),
        "{elapsed:?}"
    );

    let mut body = cell
        .call(read_request(&group, &blob_id, None))
        .await
        .into_body();
    take(&mut body, 300).await;
    let stopped = Instant::now();
    cell.state.closing.begin();
    assert!(ends_with_an_error(&mut body).await);
    assert!(stopped.elapsed() < Duration::from_secs(1));
}

#[tokio::test]
async fn a_download_needs_the_groups_token() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let agent = pair_agent(&cell, &sponsor, 30).await;
    let mut group = TestGroup::create(&cell, &sponsor).await;
    let reference = key_package_ref(&agent.key_packages[0], &cell.host);
    let welcomes = vec![welcome(&[reference], b"welcome")];
    assert_eq!(
        group.commit(&cell, welcomes, &[]).await.status,
        StatusCode::OK
    );
    let (upload_id, blob_id) = start(&cell, &group, 104).await;
    patch(&cell, &upload_id, 0, &[9; 104]).await;
    let path = format!("/v1/blobs/{blob_id}");
    let status = |request: axum::http::request::Builder| async {
        cell.send(request.body(Body::empty()).unwrap()).await.status
    };
    let bare = Request::get(&path).header("flare-group", &group.group_id);
    assert_eq!(status(bare).await, StatusCode::UNAUTHORIZED);
    let unnamed =
        Request::get(&path).header(header::AUTHORIZATION, format!("Bearer {}", group.bearer()));
    assert_eq!(status(unnamed).await, StatusCode::UNAUTHORIZED);
    let other = group_of_one(&cell).await;
    let theirs = with_token(Method::GET, &path, &other.bearer(), &other.group_id);
    assert_eq!(status(theirs).await, StatusCode::NOT_FOUND);
    let old = group.bearer();
    assert_eq!(
        group.commit(&cell, Vec::new(), &[]).await.status,
        StatusCode::OK
    );
    let behind = with_token(Method::GET, &path, &old, &group.group_id);
    assert_eq!(status(behind).await, StatusCode::UNAUTHORIZED);
    let by_agent = with_token(Method::GET, &path, &agent.token, &group.group_id);
    let read: TestResponse = cell.send(by_agent.body(Body::empty()).unwrap()).await;
    assert_eq!(read.status, StatusCode::OK);
    assert_eq!(read.body.as_ref(), &[9; 104]);
}

#[tokio::test]
async fn a_member_device_reads_with_its_signature() {
    // Kept, so the reads below do not end the blob.
    let keep = [("FLARE_BLOB_RETENTION", "keep".to_owned())];
    let cell = TestCell::start_with_settings("cell.test", &keep).await;
    let owner = TestClient::new_account(&cell).await;
    let member = TestClient::new_account(&cell).await;
    let mut group = TestGroup::create(&cell, &owner).await;
    let refs = claimed_refs(&cell, &member).await;
    let welcomes = vec![welcome(&refs, &random_bytes(32))];
    assert_eq!(
        group.commit(&cell, welcomes, &[]).await.status,
        StatusCode::OK
    );
    let bytes = random_bytes(104);
    let (upload_id, blob_id) = start(&cell, &group, 104).await;
    patch(&cell, &upload_id, 0, &bytes).await;
    let path = format!("/v1/blobs/{blob_id}");
    let read = |client| client_read(&cell, client, &path);
    let first = read(&member).await;
    assert_eq!(first.status, StatusCode::OK);
    assert_eq!(first.body.as_ref(), bytes.as_slice());
    // One commit behind: the member has not read it, and still reads.
    assert_eq!(
        group.commit(&cell, Vec::new(), &[]).await.status,
        StatusCode::OK
    );
    assert_eq!(read(&member).await.status, StatusCode::OK);
    // A joiner the next commit adds reads before it uses any token.
    let joiner = TestClient::new_account(&cell).await;
    let joined = vec![welcome(
        &claimed_refs(&cell, &joiner).await,
        &random_bytes(32),
    )];
    assert_eq!(
        group.commit(&cell, joined, &[]).await.status,
        StatusCode::OK
    );
    assert_eq!(read(&joiner).await.body.as_ref(), bytes.as_slice());
    assert_eq!(group.remove(&cell, &refs).await.status, StatusCode::OK);
    assert_eq!(read(&member).await.status, StatusCode::NOT_FOUND);
    let stranger = TestClient::new_account(&cell).await;
    TestGroup::create(&cell, &stranger).await;
    assert_eq!(read(&stranger).await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_cancelled_upload_ends_its_readers() {
    let cell = TestCell::start().await;
    let group = group_of_one(&cell).await;
    let (upload_id, blob_id) = start(&cell, &group, 1024).await;
    patch(&cell, &upload_id, 0, &[1; 300]).await;
    let waiting = cell
        .call(read_request(&group, &blob_id, Some("bytes=500-")))
        .await;
    let mut body = waiting.into_body();
    assert!(
        timeout(Duration::from_millis(100), body.frame())
            .await
            .is_err()
    );
    let cancel = Request::delete(format!("/v1/uploads/{upload_id}"));
    let cancelled = cell.send(cancel.body(Body::empty()).unwrap()).await;
    assert_eq!(cancelled.status, StatusCode::NO_CONTENT);
    assert!(
        timeout(Duration::from_secs(5), ends_with_an_error(&mut body))
            .await
            .unwrap()
    );
    let again = cell.send(read_request(&group, &blob_id, None)).await;
    assert_eq!(again.status, StatusCode::NOT_FOUND);
}
