//! Blob abuse guards (docs/guidelines/delivery.md D11 to D13): room,
//! network concurrency, refundable read budgets and charged failures.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use flare_server::ratelimit::{Class, kib};
use http_body_util::BodyExt;
use support::client::TestClient;
use support::group::TestGroup;
use support::{TestCell, TestResponse};

async fn group(cell: &TestCell) -> TestGroup {
    TestGroup::create(cell, &TestClient::new_account(cell).await).await
}

async fn start(cell: &TestCell, group: &TestGroup, size: u64) -> TestResponse {
    let req = Request::post("/v1/blobs")
        .header(header::AUTHORIZATION, format!("Bearer {}", group.bearer()))
        .header("flare-group", &group.group_id)
        .header("upload-length", size)
        .header("upload-complete", "?0");
    cell.send(req.body(Body::empty()).unwrap()).await
}

fn read(group: &TestGroup, id: &str) -> Request<Body> {
    Request::get(format!("/v1/blobs/{id}"))
        .header(header::AUTHORIZATION, format!("Bearer {}", group.bearer()))
        .header("flare-group", &group.group_id)
        .body(Body::empty())
        .unwrap()
}

fn piece(id: &str, bytes: Vec<u8>) -> Request<Body> {
    Request::patch(format!("/v1/uploads/{id}"))
        .header("upload-offset", "0")
        .body(Body::from(bytes))
        .unwrap()
}

#[tokio::test]
async fn no_room_refuses_start_and_degrades_monitor() {
    let settings = [("FLARE_BLOB_MIN_FREE_BYTES", u64::MAX.to_string())];
    let cell = TestCell::start_with_settings("cell.test", &settings).await;
    let group = group(&cell).await;
    let response = start(&cell, &group, 104).await;
    assert_eq!(response.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.json()["detail"], "no room for blobs");
    let request = Request::get("/v1/monitor").body(Body::empty()).unwrap();
    let monitor = cell.send(request).await;
    assert_eq!(monitor.status, StatusCode::OK);
    assert_eq!(monitor.json()["degraded"], serde_json::json!(["blobs"]));
    assert_eq!(
        std::fs::read_dir(&cell.state.config.upload_dir)
            .unwrap()
            .count(),
        0
    );
}

#[tokio::test]
async fn a_network_holds_at_most_64_reads_and_pieces_together() {
    let cell = TestCell::start().await;
    let group = group(&cell).await;
    let upload = start(&cell, &group, 104).await.json();
    let id = upload["blob_id"].as_str().unwrap();
    let upload_id = upload["upload_id"].as_str().unwrap();
    let mut bodies = Vec::new();
    for _ in 0..64 {
        let response = cell.call(read(&group, id)).await;
        assert_eq!(response.status(), StatusCode::OK);
        bodies.push(response.into_body());
    }
    let response = cell.send(read(&group, id)).await;
    assert_eq!(response.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.json()["detail"], "too many blob requests");
    // A place comes back when a request ends: the wait is a second.
    assert_eq!(response.headers[header::RETRY_AFTER], "1");
    assert_eq!(
        cell.send(piece(upload_id, vec![1])).await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
    let mut other = read(&group, id);
    other
        .headers_mut()
        .insert("x-forwarded-for", "198.51.100.7".parse().unwrap());
    assert_eq!(cell.call(other).await.status(), StatusCode::OK);
    drop(bodies.pop());
    assert_eq!(
        cell.send(piece(upload_id, vec![1; 104])).await.status,
        StatusCode::NO_CONTENT
    );
    drop(bodies);
    assert_eq!(cell.send(read(&group, id)).await.status, StatusCode::OK);
}

#[tokio::test]
async fn dropped_read_refunds_every_byte_not_yielded() {
    let cell = TestCell::start_limited().await;
    let group = group(&cell).await;
    let upload = start(&cell, &group, 1 << 20).await.json();
    let id = upload["blob_id"].as_str().unwrap();
    let upload_id = upload["upload_id"].as_str().unwrap();
    assert_eq!(
        cell.send(piece(upload_id, vec![1; 1 << 20])).await.status,
        StatusCode::NO_CONTENT
    );
    let request = read(&group, id);
    let network = cell.state.limiter.network_key(request.headers(), None);
    let mut body = cell.call(request).await.into_body();
    let chunk = body.frame().await.unwrap().unwrap().into_data().unwrap();
    let used = kib(chunk.len());
    assert!(used > 0 && used < 1024);
    drop(body);
    let left = (1 << 20) - used;
    assert!(
        cell.state
            .limiter
            .check_cost(Class::BlobReadBytes, &network, left, cell.clock.now())
            .is_ok()
    );
    assert!(
        cell.state
            .limiter
            .check(Class::BlobReadBytes, &network, cell.clock.now())
            .is_err()
    );
}

#[tokio::test]
async fn failed_download_authentication_is_charged_before_proof() {
    let cell = TestCell::start_limited().await;
    let request = || {
        Request::get("/v1/blobs/not-an-id")
            .body(Body::empty())
            .unwrap()
    };
    for _ in 0..600 {
        assert_eq!(cell.send(request()).await.status, StatusCode::UNAUTHORIZED);
    }
    assert_eq!(
        cell.send(request()).await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
    let mut head = request();
    *head.method_mut() = Method::HEAD;
    assert_eq!(cell.send(head).await.status, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn tiny_starts_cost_eight_mib_and_networks_bound_many_groups() {
    let cell = TestCell::start_limited().await;
    for _ in 0..4 {
        let group = group(&cell).await;
        for _ in 0..128 {
            assert_eq!(start(&cell, &group, 1).await.status, StatusCode::CREATED);
        }
        assert_eq!(
            start(&cell, &group, 1).await.status,
            StatusCode::TOO_MANY_REQUESTS
        );
    }
    let fifth = group(&cell).await;
    assert_eq!(
        start(&cell, &fifth, 1).await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
}
