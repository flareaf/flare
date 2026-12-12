//! What time, a lost connection and a stop do to a piece
//! (docs/guidelines/delivery.md D11, D12, D13): a piece keeps what arrived
//! however its body ends, ends after too little progress in 60 seconds,
//! may take longer than the deadline and be larger than the body limit, is
//! written one at a time, and completion follows the offset alone.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::io;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{Method, Request, StatusCode, header};
use flare_server::error::ApiError;
use flare_server::refusal;
use flare_server::service::blobs::append;
use support::client::{TestClient, random_bytes};
use support::group::TestGroup;
use support::{TestCell, TestResponse};
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep, timeout};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;
use tower::ServiceExt;

type Chunk = Result<Bytes, io::Error>;

async fn setup(length: u64) -> (TestCell, TestGroup, String, String) {
    let cell = TestCell::start().await;
    let group = TestGroup::create(&cell, &TestClient::new_account(&cell).await).await;
    let request = Request::post("/v1/blobs")
        .header(header::AUTHORIZATION, format!("Bearer {}", group.bearer()))
        .header("flare-group", &group.group_id)
        .header("upload-length", length.to_string())
        .header("upload-complete", "?0");
    let started = cell.send(request.body(Body::empty()).unwrap()).await;
    assert_eq!(started.status, StatusCode::CREATED);
    let upload = started.json();
    let text = |name: &str| upload[name].as_str().unwrap().to_owned();
    (cell, group, text("upload_id"), text("blob_id"))
}

fn piece(upload_id: &str, at: usize, body: Body) -> Request<Body> {
    let request =
        Request::patch(format!("/v1/uploads/{upload_id}")).header("upload-offset", at.to_string());
    request.body(body).unwrap()
}

async fn offset(cell: &TestCell, upload_id: &str) -> (StatusCode, Option<String>, Option<String>) {
    let request = Request::head(format!("/v1/uploads/{upload_id}"));
    let answer = cell.send(request.body(Body::empty()).unwrap()).await;
    let text = |name: &str| {
        answer
            .headers
            .get(name)
            .map(|value| value.to_str().unwrap().to_owned())
    };
    (
        answer.status,
        text("upload-offset"),
        text("upload-complete"),
    )
}

async fn download(cell: &TestCell, group: &TestGroup, blob_id: &str) -> TestResponse {
    let request = Request::builder()
        .method(Method::GET)
        .uri(format!("/v1/blobs/{blob_id}"))
        .header(header::AUTHORIZATION, format!("Bearer {}", group.bearer()))
        .header("flare-group", &group.group_id);
    cell.send(request.body(Body::empty()).unwrap()).await
}

/// A body that sends `chunks`, then waits for ever.
fn stalls(chunks: Vec<Bytes>) -> Body {
    let sent = tokio_stream::iter(chunks.into_iter().map(Chunk::Ok));
    Body::from_stream(sent.chain(tokio_stream::pending()))
}

/// Waits until no piece holds the upload's place.
async fn place_free(cell: &TestCell, upload_id: &str) {
    timeout(Duration::from_secs(5), async {
        while cell.state.upload_locks.count(&upload_id.to_owned()) > 0 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("piece releases its place");
}

#[tokio::test]
async fn dropped_append_keeps_what_arrived() {
    let (cell, group, upload_id, blob_id) = setup(104).await;
    let bytes = random_bytes(104);
    let chunks: Vec<Chunk> = vec![
        Ok(Bytes::copy_from_slice(&bytes[..20])),
        Ok(Bytes::copy_from_slice(&bytes[20..50])),
        Err(io::Error::new(io::ErrorKind::ConnectionReset, "gone")),
    ];
    let body = Body::from_stream(tokio_stream::iter(chunks));
    let ended = append(&cell.state, &upload_id, 0, body, "direct").await;
    assert_eq!(
        ended,
        Err(ApiError::Unprocessable(refusal::PIECE_ENDED_EARLY))
    );
    assert_eq!(offset(&cell, &upload_id).await.1.as_deref(), Some("50"));
    let rest = cell
        .send(piece(&upload_id, 50, Body::from(bytes[50..].to_vec())))
        .await;
    assert_eq!(rest.status, StatusCode::NO_CONTENT);
    assert_eq!(
        download(&cell, &group, &blob_id).await.body.as_ref(),
        bytes.as_slice()
    );
}

#[tokio::test]
async fn append_whose_request_is_dropped_keeps_what_arrived() {
    let (cell, _, upload_id, _) = setup(104).await;
    let (tx, rx) = mpsc::channel::<Chunk>(4);
    tx.send(Ok(Bytes::from_static(&[1; 30]))).await.unwrap();
    let body = Body::from_stream(ReceiverStream::new(rx));
    let sent = timeout(
        Duration::from_millis(200),
        cell.send(piece(&upload_id, 0, body)),
    )
    .await;
    assert!(
        sent.is_err(),
        "the request is dropped while its body is open"
    );
    drop(tx);
    place_free(&cell, &upload_id).await;
    assert_eq!(offset(&cell, &upload_id).await.1.as_deref(), Some("30"));
}

#[tokio::test(start_paused = true)]
async fn stalled_append_is_408_and_keeps_what_arrived() {
    let (cell, _, upload_id, _) = setup(104).await;
    let began = Instant::now();
    let body = stalls(vec![Bytes::from_static(&[1; 40])]);
    let answer = cell.send(piece(&upload_id, 0, body)).await;
    assert_eq!(answer.status, StatusCode::REQUEST_TIMEOUT);
    assert_eq!(answer.json()["status"], 408);
    let elapsed = began.elapsed();
    assert!(
        elapsed >= Duration::from_secs(60) && elapsed < Duration::from_secs(61),
        "{elapsed:?}"
    );
    assert_eq!(offset(&cell, &upload_id).await.1.as_deref(), Some("40"));
    assert_eq!(cell.state.upload_locks.count(&upload_id), 0);
}

#[tokio::test(start_paused = true)]
async fn slow_append_outlives_the_deadline() {
    let (cell, _, upload_id, _) = setup(262_144).await;
    let (tx, rx) = mpsc::channel::<Chunk>(4);
    tokio::spawn(async move {
        for n in 0..4u8 {
            if n > 0 {
                sleep(Duration::from_secs(20)).await;
            }
            tx.send(Ok(Bytes::from(vec![n; 65_536]))).await.unwrap();
        }
    });
    let began = Instant::now();
    let answer = cell
        .send(piece(
            &upload_id,
            0,
            Body::from_stream(ReceiverStream::new(rx)),
        ))
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert_eq!(answer.headers["upload-offset"], "262144");
    assert!(began.elapsed() >= Duration::from_secs(60));
}

#[tokio::test]
async fn piece_over_max_body_with_a_content_digest_is_not_held() {
    let length = 3 << 20;
    assert!(length > flare_server::MAX_BODY);
    let (cell, group, upload_id, blob_id) = setup(length as u64).await;
    let bytes = random_bytes(length);
    let mut request = piece(&upload_id, 0, Body::from(bytes.clone()));
    let wrong = "sha-256=:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=:";
    request
        .headers_mut()
        .insert("content-digest", wrong.parse().unwrap());
    let answer = cell.send(request).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert_eq!(answer.headers["upload-offset"], length.to_string().as_str());
    assert_eq!(
        download(&cell, &group, &blob_id).await.body.as_ref(),
        bytes.as_slice()
    );
}

#[tokio::test]
async fn a_second_piece_while_one_is_written_is_409() {
    let (cell, _, upload_id, _) = setup(104).await;
    let (tx, rx) = mpsc::channel::<Chunk>(4);
    tx.send(Ok(Bytes::from_static(&[1; 10]))).await.unwrap();
    let state = cell.state.clone();
    let id = upload_id.clone();
    let first = tokio::spawn(async move {
        append(
            &state,
            &id,
            0,
            Body::from_stream(ReceiverStream::new(rx)),
            "direct",
        )
        .await
    });
    while cell.state.upload_locks.count(&upload_id) == 0 {
        sleep(Duration::from_millis(5)).await;
    }
    let second = cell
        .send(piece(&upload_id, 0, Body::from(vec![2; 10])))
        .await;
    assert_eq!(second.status, StatusCode::CONFLICT);
    tx.send(Ok(Bytes::from_static(&[1; 5]))).await.unwrap();
    drop(tx);
    assert_eq!(first.await.unwrap(), Ok(15));
    assert_eq!(offset(&cell, &upload_id).await.1.as_deref(), Some("15"));
}

#[tokio::test(start_paused = true)]
async fn a_piece_is_kept_when_the_server_stops() {
    let (cell, _, upload_id, _) = setup(104).await;
    let router = flare_server::app(cell.state.clone());
    let request = piece(&upload_id, 0, stalls(vec![Bytes::from_static(&[1; 12])]));
    let answer = tokio::spawn(router.oneshot(request));
    // The chunk is written while the piece waits for the next one.
    sleep(Duration::from_secs(1)).await;
    let stopped = Instant::now();
    cell.state.closing.begin();
    let answer = answer.await.unwrap().unwrap();
    assert!(stopped.elapsed() < Duration::from_secs(1));
    assert_eq!(answer.status(), StatusCode::SERVICE_UNAVAILABLE);
    let kind = answer.headers()[header::CONTENT_TYPE]
        .to_str()
        .unwrap()
        .to_owned();
    assert_eq!(kind, "application/problem+json");
    assert_eq!(offset(&cell, &upload_id).await.1.as_deref(), Some("12"));
    assert_eq!(cell.state.upload_locks.count(&upload_id), 0);
}

#[tokio::test]
async fn a_staging_file_shorter_than_the_offset_ends_the_upload() {
    let (cell, _, upload_id, _) = setup(104).await;
    let first = cell
        .send(piece(&upload_id, 0, Body::from(vec![1; 40])))
        .await;
    assert_eq!(first.status, StatusCode::NO_CONTENT);
    let local = upload_id.split('@').next().unwrap();
    let staging = cell.state.config.upload_dir.join(local);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&staging)
        .unwrap()
        .set_len(20)
        .unwrap();
    let next = cell
        .send(piece(&upload_id, 40, Body::from(vec![1; 10])))
        .await;
    assert_eq!(next.status, StatusCode::NOT_FOUND);
    assert_eq!(offset(&cell, &upload_id).await.0, StatusCode::NOT_FOUND);
    assert!(!staging.exists());
}

#[tokio::test]
async fn a_connection_that_drops_after_the_last_byte_completes_the_blob() {
    let (cell, group, upload_id, blob_id) = setup(104).await;
    let bytes = random_bytes(104);
    let chunks: Vec<Chunk> = vec![
        Ok(Bytes::copy_from_slice(&bytes)),
        Err(io::Error::new(io::ErrorKind::ConnectionReset, "gone")),
    ];
    let ended = append(
        &cell.state,
        &upload_id,
        0,
        Body::from_stream(tokio_stream::iter(chunks)),
        "direct",
    )
    .await;
    assert_eq!(
        ended,
        Err(ApiError::Unprocessable(refusal::PIECE_ENDED_EARLY))
    );
    let (_, at, complete) = offset(&cell, &upload_id).await;
    assert_eq!(
        (at.as_deref(), complete.as_deref()),
        (Some("104"), Some("?1"))
    );
    assert_eq!(
        download(&cell, &group, &blob_id).await.body.as_ref(),
        bytes.as_slice()
    );
}

#[tokio::test(start_paused = true)]
async fn trickling_bytes_does_not_restart_the_progress_window() {
    let (cell, _, upload_id, _) = setup(104).await;
    let (tx, rx) = mpsc::channel::<Chunk>(4);
    let producer = tokio::spawn(async move {
        for _ in 0..4 {
            if tx.send(Ok(Bytes::from_static(b"x"))).await.is_err() {
                return;
            }
            sleep(Duration::from_secs(29)).await;
        }
    });
    let began = Instant::now();
    let answer = cell
        .send(piece(
            &upload_id,
            0,
            Body::from_stream(ReceiverStream::new(rx)),
        ))
        .await;
    assert_eq!(answer.status, StatusCode::REQUEST_TIMEOUT);
    assert_eq!(began.elapsed(), Duration::from_secs(60));
    assert_eq!(offset(&cell, &upload_id).await.1.as_deref(), Some("3"));
    producer.abort();
}
