//! The S3 backend against a stub (docs/guidelines/delivery.md D11 to D13): a
//! signed PUT with its length, a ranged GET and a DELETE, "no such key" as
//! the one 404 that means a missing blob, and every other refusal as the
//! provider's status. The stub keeps objects in memory and refuses what an
//! S3 service refuses: an unsigned request, and a PUT without its length.
//! Real sockets, so no test here pauses the clock.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use flare_server::address::BlobId;
use flare_server::blobs::{BlobBackend, BlobError};
use support::TestCell;
use tokio_stream::StreamExt;

const BUCKET: &str = "flare-blobs";

#[derive(Clone, Default)]
struct Stub {
    objects: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    failing: Arc<AtomicBool>,
    ignores_range: Arc<AtomicBool>,
}

fn s3_error(code: &str) -> Response {
    let body = format!("<?xml version=\"1.0\"?><Error><Code>{code}</Code></Error>");
    (StatusCode::NOT_FOUND, body).into_response()
}

async fn object(
    State(stub): State<Stub>,
    Path((bucket, key)): Path<(String, String)>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let query = uri.query().unwrap_or_default();
    if !query.contains("X-Amz-Signature") && !headers.contains_key(header::AUTHORIZATION) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if stub.failing.load(Ordering::SeqCst) {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    if bucket != BUCKET {
        return s3_error("NoSuchBucket");
    }
    let mut objects = stub.objects.lock().unwrap();
    match method {
        Method::PUT => {
            if !headers.contains_key(header::CONTENT_LENGTH) {
                return StatusCode::LENGTH_REQUIRED.into_response();
            }
            objects.insert(key, body.to_vec());
            StatusCode::OK.into_response()
        }
        Method::GET => {
            let Some(bytes) = objects.get(&key) else {
                return s3_error("NoSuchKey");
            };
            if stub.ignores_range.load(Ordering::SeqCst) {
                return (StatusCode::OK, bytes.clone()).into_response();
            }
            let range = headers[header::RANGE].to_str().unwrap();
            let (first, last) = range
                .strip_prefix("bytes=")
                .unwrap()
                .split_once('-')
                .unwrap();
            let (first, last): (usize, usize) = (first.parse().unwrap(), last.parse().unwrap());
            let part = bytes[first..=last.min(bytes.len() - 1)].to_vec();
            (StatusCode::PARTIAL_CONTENT, part).into_response()
        }
        Method::DELETE => match objects.remove(&key) {
            Some(_) => StatusCode::NO_CONTENT.into_response(),
            None => s3_error("NoSuchKey"),
        },
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

/// A stub S3 service on a port of its own, and a cell whose blobs are in
/// `bucket` there.
async fn served(bucket: &str) -> (Stub, TestCell) {
    let stub = Stub::default();
    let router = Router::new()
        .route("/{bucket}/{key}", any(object))
        .with_state(stub.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let settings = [
        ("FLARE_BLOBS", format!("s3://{bucket}")),
        ("FLARE_S3_ENDPOINT", format!("http://{address}")),
        ("FLARE_S3_ACCESS_KEY", "access".to_owned()),
        ("FLARE_S3_SECRET_KEY", "secret".to_owned()),
        ("FLARE_S3_REGION", "eu-central-1".to_owned()),
    ];
    let cell = TestCell::start_with_settings("cell.test", &settings).await;
    (stub, cell)
}

fn new_id() -> BlobId {
    BlobId::new("cell.test").unwrap()
}

async fn range(
    backend: &dyn BlobBackend,
    id: &BlobId,
    start: u64,
    len: u64,
) -> Result<Vec<u8>, BlobError> {
    let mut stream = backend.get_range(id, start, len).await?;
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        bytes.extend_from_slice(&chunk.map_err(BlobError::Io)?);
    }
    Ok(bytes)
}

#[tokio::test]
async fn s3_round_trip_put_range_get_delete() {
    let (stub, cell) = served(BUCKET).await;
    let id = new_id();
    let file = tempfile::NamedTempFile::new().unwrap();
    let bytes: Vec<u8> = (0..=255).collect();
    std::fs::write(file.path(), &bytes).unwrap();
    cell.state.blobs.put_file(&id, file.path()).await.unwrap();
    let key = id.to_string().split('@').next().unwrap().to_owned();
    assert_eq!(stub.objects.lock().unwrap()[&key], bytes);
    let part = range(cell.state.blobs.as_ref(), &id, 10, 5).await.unwrap();
    assert_eq!(part, &bytes[10..15]);
    cell.state.blobs.delete(&id).await.unwrap();
    assert!(stub.objects.lock().unwrap().is_empty());
    let gone = range(cell.state.blobs.as_ref(), &id, 0, 1).await;
    assert!(matches!(gone, Err(BlobError::NotFound)));
}

#[tokio::test]
async fn s3_missing_object_is_not_found() {
    let (_, cell) = served(BUCKET).await;
    let missing = range(cell.state.blobs.as_ref(), &new_id(), 0, 1).await;
    assert!(matches!(missing, Err(BlobError::NotFound)));
    // Deleting what is not there is done.
    assert!(cell.state.blobs.delete(&new_id()).await.is_ok());
}

#[tokio::test]
async fn s3_provider_error_is_reported() {
    let (stub, cell) = served(BUCKET).await;
    stub.failing.store(true, Ordering::SeqCst);
    let failed = range(cell.state.blobs.as_ref(), &new_id(), 0, 1).await;
    assert!(matches!(failed, Err(BlobError::Provider(500))));
    assert!(matches!(
        cell.state.blobs.delete(&new_id()).await,
        Err(BlobError::Provider(500))
    ));

    // A bucket that is not there is a wrong setting, never a missing blob.
    let (_, wrong) = served("no-such-bucket").await;
    let missing = range(wrong.state.blobs.as_ref(), &new_id(), 0, 1).await;
    assert!(matches!(missing, Err(BlobError::Provider(404))));
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), b"bytes").unwrap();
    let put = wrong.state.blobs.put_file(&new_id(), file.path()).await;
    assert!(matches!(put, Err(BlobError::Provider(404))));
    assert!(matches!(
        wrong.state.blobs.delete(&new_id()).await,
        Err(BlobError::Provider(404))
    ));
}

#[tokio::test]
async fn s3_refuses_a_whole_object_in_answer_to_a_range() {
    let (stub, cell) = served(BUCKET).await;
    let id = new_id();
    stub.objects
        .lock()
        .unwrap()
        .insert(id.address().local().to_owned(), vec![3; 104]);
    stub.ignores_range.store(true, Ordering::SeqCst);
    let answer = range(cell.state.blobs.as_ref(), &id, 50, 10).await;
    assert!(matches!(answer, Err(BlobError::Provider(200))));
}
