//! Synthetic mailbox probe (docs/crime-metrics.md; delivery D2, D5, D7).
//! A fixture group sends over a real cell socket. Its receiving device
//! reads and acknowledges with signatures. No Crime credential is used.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use serde_json::{Value, json};
use support::TestCell;
use support::client::{Signing, TestClient};
use support::group::{TestGroup, claimed_refs, mailbox, welcome};
use time::OffsetDateTime;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::time::timeout;

const LIMIT: Duration = Duration::from_secs(5);
const FAST: Duration = Duration::from_secs(2);

async fn wire(address: SocketAddr, request: Request<Body>, body: &[u8]) -> (u16, String) {
    let mut socket = TcpStream::connect(address).await.unwrap();
    let mut head = format!(
        "{} {} HTTP/1.1\r\nConnection: close\r\nContent-Length: {}\r\n",
        request.method(),
        request.uri(),
        body.len()
    );
    for (name, value) in request.headers() {
        head.push_str(&format!("{name}: {}\r\n", value.to_str().unwrap()));
    }
    head.push_str("\r\n");
    socket.write_all(head.as_bytes()).await.unwrap();
    socket.write_all(body).await.unwrap();
    let mut response = String::new();
    socket.read_to_string(&mut response).await.unwrap();
    decode_http(&response).expect("complete HTTP response")
}

fn decode_http(response: &str) -> Option<(u16, String)> {
    let (head, mut body) = response.split_once("\r\n\r\n")?;
    let status = head
        .lines()
        .next()?
        .strip_prefix("HTTP/1.1 ")?
        .split_ascii_whitespace()
        .next()?
        .parse()
        .ok()?;
    let headers = head.lines().skip(1);
    if headers
        .clone()
        .any(|line| line.eq_ignore_ascii_case("transfer-encoding: chunked"))
    {
        let mut decoded = String::new();
        loop {
            let (size, rest) = body.split_once("\r\n")?;
            let size = usize::from_str_radix(size, 16).ok()?;
            if size == 0 {
                return (rest == "\r\n").then_some((status, decoded));
            }
            decoded.push_str(rest.get(..size)?);
            body = rest.get(size..)?.strip_prefix("\r\n")?;
        }
    }
    let length = headers
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .map(|(_, value)| value.trim().parse::<usize>());
    let length = match length {
        Some(result) => result.ok()?,
        None if body.is_empty() => 0,
        None => return None,
    };
    (body.len() == length).then(|| (status, body.to_owned()))
}

fn frames(response: (u16, String)) -> Vec<Value> {
    assert_eq!(response.0, 200);
    response
        .1
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

async fn signed(
    cell: &TestCell,
    device: &TestClient,
    address: SocketAddr,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (u16, String) {
    let nonce = device.nonce(cell).await;
    let signing = Signing {
        keyid: device.id(),
        nonce: &nonce,
        created: cell.clock.unix(),
    };
    let bytes = body.map(|json| serde_json::to_vec(&json).unwrap());
    let request = device.request(cell, method, path, bytes.as_deref(), &signing);
    wire(address, request, bytes.as_deref().unwrap_or_default()).await
}

async fn send(address: SocketAddr, group: &TestGroup, key: &str, bytes: &[u8]) -> u16 {
    let request = Request::post(format!("/v1/groups/{}/messages", group.group_id))
        .header("host", "cell.test")
        .header("authorization", format!("Bearer {}", group.bearer()))
        .header("idempotency-key", key)
        .header("content-type", "application/mls")
        .body(Body::empty())
        .unwrap();
    wire(address, request, bytes).await.0
}

async fn round_trip(cell: &TestCell, device: &TestClient, group: &TestGroup, address: SocketAddr) {
    let payload = b"synthetic fixture only";
    assert_eq!(send(address, group, "probe-send", payload).await, 202);
    let read = |path| signed(cell, device, address, Method::GET, path, None);
    let before = frames(read("/v1/mailbox?follow=false").await);
    assert_eq!(before.len(), 2);
    assert_eq!(before[0]["type"], "item");
    let seq = before[0]["seq"].as_u64().unwrap();
    assert_eq!(before[0]["kind"], "message");
    assert_eq!(before[0]["group_id"], group.group_id);
    assert_eq!(before[0]["ciphertext"], support::client::b64url(payload));
    assert_eq!(before[1]["type"], "end");
    let ack = signed(
        cell,
        device,
        address,
        Method::POST,
        "/v1/mailbox/acks",
        Some(json!({ "through_seq": seq })),
    )
    .await;
    assert_eq!(ack, (204, String::new()));
    assert_eq!(
        frames(read("/v1/mailbox?follow=false").await),
        [json!({"type": "end"})]
    );
}

#[test]
fn truncated_chunked_response_is_not_a_pass() {
    let head = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
    assert!(decode_http(&format!("{head}4\r\ntest\r\n")).is_none());
    assert_eq!(
        decode_http(&format!("{head}4\r\ntest\r\n0\r\n\r\n")),
        Some((200, "test".into()))
    );
}

#[tokio::test]
async fn local_mailbox_round_trip() {
    let cell = TestCell::start().await;
    let sender = TestClient::new_account(&cell).await;
    let device = TestClient::new_account(&cell).await;
    let mut group = TestGroup::create(&cell, &sender).await;
    assert_eq!(group.add(&cell, &[&device]).await.status, StatusCode::OK);
    let welcome = &mailbox(&cell, &device).await[0];
    assert_eq!(welcome["kind"], "welcome");
    let setup_ack = device
        .signed(
            &cell,
            Method::POST,
            "/v1/mailbox/acks",
            Some(json!({ "through_seq": welcome["seq"] })),
        )
        .await;
    assert_eq!(setup_ack.status, StatusCode::NO_CONTENT);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel();
    let served = tokio::spawn(flare_server::serve(listener, cell.state.clone(), async {
        let _ = stopped.await;
    }));
    let started = Instant::now();
    let observed_at = OffsetDateTime::now_utc().unix_timestamp();
    let mut run = tokio::spawn(async move { round_trip(&cell, &device, &group, address).await });
    let result = timeout(LIMIT, &mut run).await;
    if result.is_err() {
        run.abort();
        let _ = run.await;
    }
    let passed = matches!(result, Ok(Ok(())));
    let within_2s = passed && started.elapsed() <= FAST;
    stop.send(()).unwrap();
    timeout(LIMIT, served).await.unwrap().unwrap().unwrap();
    println!(
        "FLARE_PROBE {}",
        json!({ "observedAt": observed_at, "attempted": 1, "passed": u8::from(passed), "within_2s": u8::from(within_2s) })
    );
    assert!(passed, "synthetic mailbox round trip failed");
}

#[tokio::test]
async fn window_counts_commit_welcome_and_fanout_once_even_on_replay() {
    let dir = tempfile::tempdir().unwrap();
    let snapshots = dir.path().join("snapshots");
    let settings = [
        ("FLARE_METRICS_DIR", snapshots.display().to_string()),
        ("FLARE_METRICS_TIER", "staging".into()),
    ];
    let cell = TestCell::start_with_settings("cell.test", &settings).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel();
    let served = tokio::spawn(flare_server::serve(listener, cell.state.clone(), async {
        let _ = stopped.await;
    }));
    let readiness = Request::get("/v1/monitor")
        .header("host", "cell.test")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        timeout(LIMIT, wire(address, readiness, b""))
            .await
            .unwrap()
            .0,
        200
    );
    timeout(LIMIT, async {
        while !snapshots.join(".flare-delivery-state.json").is_file() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    cell.advance(86_400); // The startup day is partial.

    let owner = TestClient::new_account(&cell).await;
    let mut group = TestGroup::create(&cell, &owner).await;
    let refs = claimed_refs(&cell, &owner).await;
    let (body, next) = group.commit_body(vec![welcome(&refs, b"fixture welcome")], &[]);
    for _ in 0..2 {
        let response = cell
            .send(group.commit_request("metrics-replay", &body))
            .await;
        assert_eq!(response.status, StatusCode::OK);
    }
    (group.token, group.epoch) = (next, 1);
    for _ in 0..2 {
        assert_eq!(
            timeout(
                LIMIT,
                send(address, &group, "send-replay", b"fixture message")
            )
            .await
            .unwrap(),
            202
        );
    }
    cell.advance(86_400 + 600);
    stop.send(()).unwrap();
    timeout(LIMIT, served).await.unwrap().unwrap().unwrap();
    let bytes = std::fs::read(snapshots.join("delivery-2026-01-02.json")).unwrap();
    let window: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        window,
        json!({
            "sourceTier": "staging", "sourceCell": "cell.test",
            "metric": "flare_delivery_window_v1",
            "windowStart": "2026-01-02T00:00:00Z", "counts": { "queued": 3, "expired": 0 }
        })
    );
}
