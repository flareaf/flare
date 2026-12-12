//! What bounds blobs (docs/guidelines/delivery.md D11, D12, D13;
//! ARCHITECTURE.md §6, §7): the unsigned upload calls by network, the bytes
//! a group starts uploading, the pieces of one owner's uploads, the bytes a
//! network reads, and a sweep that stops when the backend is down.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use flare_server::address::BlobId;
use flare_server::blobs::{BlobBackend, BlobError, ByteStream};
use flare_server::service::blob_sweep::sweep;
use flare_server::store::blobs::BlobState;
use http_body_util::BodyExt;
use support::client::TestClient;
use support::group::TestGroup;
use support::{TestCell, TestResponse};

const FORWARDED: &str = "x-forwarded-for";
const HUNDRED_MIB: u64 = 104_857_600;

/// A 429, as a problem body.
fn limited(response: &TestResponse) {
    assert_eq!(response.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        response.headers[header::CONTENT_TYPE],
        "application/problem+json"
    );
}

fn from(builder: axum::http::request::Builder, address: &str, body: Body) -> Request<Body> {
    builder.header(FORWARDED, address).body(body).unwrap()
}

fn with_token(method: Method, path: &str, group: &TestGroup) -> axum::http::request::Builder {
    Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {}", group.bearer()))
        .header("flare-group", &group.group_id)
}

async fn start(cell: &TestCell, group: &TestGroup, length: u64) -> TestResponse {
    let request = with_token(Method::POST, "/v1/blobs", group)
        .header("upload-length", length.to_string())
        .header("upload-complete", "?0");
    cell.send(request.body(Body::empty()).unwrap()).await
}

/// A started upload: its upload id and blob id.
async fn started(cell: &TestCell, group: &TestGroup, length: u64) -> (String, String) {
    let answer = start(cell, group, length).await;
    assert_eq!(answer.status, StatusCode::CREATED);
    let upload = answer.json();
    let text = |name: &str| upload[name].as_str().unwrap().to_owned();
    (text("upload_id"), text("blob_id"))
}

fn piece(upload_id: &str, at: u64, bytes: Vec<u8>) -> (axum::http::request::Builder, Body) {
    let builder =
        Request::patch(format!("/v1/uploads/{upload_id}")).header("upload-offset", at.to_string());
    (builder, Body::from(bytes))
}

async fn group(cell: &TestCell) -> TestGroup {
    TestGroup::create(cell, &TestClient::new_account(cell).await).await
}

#[tokio::test]
async fn unsigned_upload_calls_are_limited_per_network() {
    let cell = TestCell::start_limited().await;
    let nobody = "aaaaaaaaaaaaaaaaaaaaaaaaab@cell.test";
    let path = format!("/v1/uploads/{nobody}");
    let head = |address| cell.send(from(Request::head(&path), address, Body::empty()));
    for _ in 0..600 {
        assert_eq!(head("203.0.113.7").await.status, StatusCode::NOT_FOUND);
    }
    limited(&head("203.0.113.7").await);
    let cancel = from(Request::delete(&path), "203.0.113.7", Body::empty());
    limited(&cell.send(cancel).await);
    let (builder, body) = piece(nobody, 0, vec![1]);
    limited(&cell.send(from(builder, "203.0.113.7", body)).await);
    assert_eq!(head("198.51.100.7").await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn upload_bytes_are_limited_per_group() {
    let cell = TestCell::start_limited().await;
    let ours = group(&cell).await;
    for _ in 0..10 {
        assert_eq!(
            start(&cell, &ours, HUNDRED_MIB).await.status,
            StatusCode::CREATED
        );
    }
    limited(&start(&cell, &ours, HUNDRED_MIB).await);
    let theirs = group(&cell).await;
    assert_eq!(
        start(&cell, &theirs, HUNDRED_MIB).await.status,
        StatusCode::CREATED
    );
}

#[tokio::test]
async fn pieces_are_limited_per_owner() {
    let cell = TestCell::start_limited().await;
    let ours = group(&cell).await;
    let (upload_id, _) = started(&cell, &ours, 128).await;
    for at in 0..120 {
        let (builder, body) = piece(&upload_id, at, vec![1]);
        let answer = cell.send(builder.body(body).unwrap()).await;
        assert_eq!(answer.status, StatusCode::NO_CONTENT, "{at}");
    }
    let (builder, body) = piece(&upload_id, 120, vec![1]);
    limited(&cell.send(builder.body(body).unwrap()).await);
    let head = Request::head(format!("/v1/uploads/{upload_id}"));
    let head = cell.send(head.body(Body::empty()).unwrap()).await;
    assert_eq!(head.headers["upload-offset"], "120");
}

#[tokio::test]
async fn read_bytes_are_limited_per_network() {
    let cell = TestCell::start_limited().await;
    let ours = group(&cell).await;
    let (upload_id, blob_id) = started(&cell, &ours, HUNDRED_MIB).await;
    let (builder, body) = piece(&upload_id, 0, vec![0; HUNDRED_MIB as usize]);
    let stored = cell.send(builder.body(body).unwrap()).await;
    assert_eq!(stored.status, StatusCode::NO_CONTENT);
    let path = format!("/v1/blobs/{blob_id}");
    // Only bytes taken by the response body stay charged.
    let read = |method: Method, address: &'static str, range: Option<&'static str>| {
        let mut builder = with_token(method, &path, &ours);
        if let Some(range) = range {
            builder = builder.header(header::RANGE, range);
        }
        cell.call(from(builder, address, Body::empty()))
    };
    for _ in 0..10 {
        let response = read(Method::GET, "203.0.113.7", None).await;
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body();
        while let Some(chunk) = body.frame().await {
            chunk.unwrap();
        }
    }
    let over = read(Method::GET, "203.0.113.7", None).await;
    assert_eq!(over.status(), StatusCode::TOO_MANY_REQUESTS);
    // 1000 of the 1024 MiB are spent: the last 24 MiB go to a range, and
    // then even one byte is refused.
    let rest = read(Method::GET, "203.0.113.7", Some("bytes=0-25165823")).await;
    assert_eq!(rest.status(), StatusCode::PARTIAL_CONTENT);
    let mut body = rest.into_body();
    while let Some(chunk) = body.frame().await {
        chunk.unwrap();
    }
    let one = read(Method::GET, "203.0.113.7", Some("bytes=0-0")).await;
    assert_eq!(one.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        read(Method::HEAD, "203.0.113.7", None).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        read(Method::GET, "198.51.100.7", None).await.status(),
        StatusCode::OK
    );
}

/// A backend whose deletes all fail, counted.
#[derive(Default)]
struct Down {
    deletes: AtomicUsize,
}

#[async_trait]
impl BlobBackend for Down {
    async fn put_file(&self, _: &BlobId, _: &Path) -> Result<(), BlobError> {
        Err(BlobError::Provider(503))
    }

    async fn get_range(&self, _: &BlobId, _: u64, _: u64) -> Result<ByteStream, BlobError> {
        Err(BlobError::Provider(503))
    }

    async fn delete(&self, _: &BlobId) -> Result<(), BlobError> {
        self.deletes.fetch_add(1, Ordering::SeqCst);
        Err(BlobError::Provider(503))
    }
}

#[tokio::test]
async fn a_sweep_ends_when_the_backend_is_down() {
    let cell = TestCell::start().await;
    let ours = group(&cell).await;
    let mut blobs = Vec::new();
    for _ in 0..5 {
        let (upload_id, blob_id) = started(&cell, &ours, 104).await;
        let (builder, body) = piece(&upload_id, 0, vec![3; 104]);
        assert_eq!(
            cell.send(builder.body(body).unwrap()).await.status,
            StatusCode::NO_CONTENT
        );
        blobs.push(blob_id.parse::<BlobId>().unwrap());
    }
    cell.advance(30 * 86_400);
    let down = Arc::new(Down::default());
    let mut state = cell.state.clone();
    state.blobs = down.clone();
    assert_eq!(sweep(&state, cell.clock.now()).await, Ok(0));
    assert_eq!(down.deletes.load(Ordering::SeqCst), 3);
    for blob_id in blobs {
        let row = cell.state.store.blob_get(blob_id).await.unwrap().unwrap();
        assert_eq!(row.state, BlobState::Complete);
    }
}
