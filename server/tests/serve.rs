//! The cell over a real socket (docs/guidelines/delivery.md D5, D7, D18;
//! ARCHITECTURE.md §5): `flare_server::serve` is what the binary runs. A
//! followed stream delivers over TCP, a stop ends it cleanly, with no line
//! of its own, so that `serve` returns instead of waiting for a request
//! that would never finish, and a connection that takes nothing is closed.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::fs;
use std::future::{Future, poll_fn};
use std::io;
use std::net::SocketAddr;
use std::task::Poll;
use std::time::Duration;

use axum::http::Method;
use flare_server::api::delivery::mailbox::ItemKind;
use flare_server::service;
use serde_json::{Value, json};
use support::TestCell;
use support::client::{Signing, TestClient, sign_request};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::timeout;

/// Longer than anything here takes: a wait that reaches it has failed.
const LONG: Duration = Duration::from_secs(3);
/// How long a write may make no progress on a cell these tests serve.
const STALLED_AFTER: Duration = Duration::from_millis(200);

/// `cell` served with `STALLED_AFTER`, where to reach it, how to stop it,
/// and what `serve_with` returns.
async fn served(cell: &TestCell) -> (SocketAddr, oneshot::Sender<()>, JoinHandle<io::Result<()>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let stopped = async {
        let _ = stopped.await;
    };
    let state = cell.state.clone();
    let serving = flare_server::serve_with(listener, state, stopped, STALLED_AFTER);
    (address, stop, tokio::spawn(serving))
}

/// A connection read as text, a piece at a time.
struct Wire {
    socket: TcpStream,
    unread: Vec<u8>,
}

impl Wire {
    /// What arrives up to and including `end`.
    async fn until(&mut self, end: &str) -> String {
        loop {
            let found = self
                .unread
                .windows(end.len())
                .position(|window| window == end.as_bytes());
            if let Some(at) = found {
                let taken: Vec<u8> = self.unread.drain(..at + end.len()).collect();
                return String::from_utf8(taken).unwrap();
            }
            let mut piece = [0u8; 1024];
            let read = timeout(LONG, self.socket.read(&mut piece)).await;
            let read = read.expect("more bytes in time").unwrap();
            assert_ne!(read, 0, "the connection closed before {end:?}");
            self.unread.extend_from_slice(&piece[..read]);
        }
    }

    /// Everything from here until the server closes the connection.
    async fn rest(mut self) -> String {
        let closed = timeout(LONG, self.socket.read_to_end(&mut self.unread)).await;
        closed.expect("the connection closes in time").unwrap();
        String::from_utf8(self.unread).unwrap()
    }
}

/// A signed read of `client`'s mailbox, written by hand as HTTP/1.1.
async fn follow(cell: &TestCell, client: &TestClient, socket: TcpStream) -> Wire {
    let nonce = client.nonce(cell).await;
    let with = Signing {
        keyid: client.id(),
        nonce: &nonce,
        created: cell.clock.unix(),
    };
    let target_uri = format!("https://{}/v1/mailbox", cell.host);
    let signed = sign_request(&client.device, &Method::GET, &target_uri, None, &with);
    let request = format!(
        "GET /v1/mailbox HTTP/1.1\r\nHost: {}\r\nSignature-Input: {}\r\nSignature: {}\r\n\r\n",
        cell.host, signed.signature_input, signed.signature
    );
    let mut wire = Wire {
        socket,
        unread: Vec::new(),
    };
    wire.socket.write_all(request.as_bytes()).await.unwrap();
    wire
}

#[tokio::test]
async fn a_stop_ends_a_followed_stream_and_serve_returns() {
    let dir = tempfile::tempdir().unwrap();
    let snapshots = dir.path().join("snapshots");
    let settings = [("FLARE_METRICS_DIR", snapshots.display().to_string())];
    let cell = TestCell::start_with_settings("cell.test", &settings).await;
    let client = TestClient::new_account(&cell).await;
    let mailbox_id = client.mailbox_id(&cell).await;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let stopped = async {
        let _ = stopped.await;
    };
    let served = tokio::spawn(flare_server::serve(listener, cell.state.clone(), stopped));
    timeout(LONG, async {
        while !snapshots.join(".flare-delivery-state.json").is_file() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    cell.advance(86_400); // The startup day is partial.

    let socket = TcpStream::connect(address).await.unwrap();
    let mut wire = follow(&cell, &client, socket).await;
    let head = wire.until("\r\n\r\n").await.to_ascii_lowercase();
    assert!(head.starts_with("http/1.1 200"), "{head}");
    assert!(head.contains("content-type: application/x-ndjson"));
    assert!(head.contains("transfer-encoding: chunked"));

    // The request's future is dropped after starting the commit. Both the
    // followed socket and the eventual snapshot must still see that item.
    let (kind, bytes) = (ItemKind::Message, b"private socket fixture".to_vec());
    let queued = service::mailbox::enqueue(&cell.state, mailbox_id, kind, None, bytes);
    let mut queued = Box::pin(queued);
    let first = poll_fn(|cx| Poll::Ready(queued.as_mut().poll(cx))).await;
    assert!(first.is_pending());
    drop(queued);
    let chunk = wire.until("\n\r\n").await;
    assert!(chunk.contains(r#""type":"item","seq":1"#), "{chunk}");

    let closed = snapshots.join("delivery-2026-01-02.json");
    assert!(!closed.exists());
    cell.advance(86_400 + 600);

    // The stop: the chunked body ends with nothing more in it, the server
    // closes the connection, and `serve` is done.
    stop.send(()).unwrap();
    assert_eq!(wire.rest().await, "0\r\n\r\n");
    let returned = timeout(LONG, served).await.expect("serve returns in time");
    returned.unwrap().unwrap();
    assert!(!cell.state.streams.is_open(&mailbox_id));
    let body: Value = serde_json::from_slice(&fs::read(closed).unwrap()).unwrap();
    assert_eq!(
        body,
        json!({
            "metric": "flare_delivery_window_v1",
            "sourceTier": "local",
            "sourceCell": "cell.test",
            "windowStart": "2026-01-02T00:00:00Z",
            "counts": { "queued": 1, "expired": 0 }
        })
    );
    assert!(!snapshots.join("delivery-2026-01-01.json").exists());
    assert!(!snapshots.join("delivery-2026-01-03.json").exists());
}

#[tokio::test]
async fn an_unusable_metrics_directory_does_not_stop_readiness() {
    let dir = tempfile::tempdir().unwrap();
    let not_a_directory = dir.path().join("file");
    fs::write(&not_a_directory, b"unrelated contents").unwrap();
    let settings = [("FLARE_METRICS_DIR", not_a_directory.display().to_string())];
    let cell = TestCell::start_with_settings("cell.test", &settings).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let served = tokio::spawn(flare_server::serve(listener, cell.state.clone(), async {
        let _ = stopped.await;
    }));
    let mut socket = TcpStream::connect(address).await.unwrap();
    socket
        .write_all(b"GET /v1/monitor HTTP/1.1\r\nHost: cell.test\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let response = Wire {
        socket,
        unread: Vec::new(),
    }
    .rest()
    .await;
    assert!(response.starts_with("HTTP/1.1 200"));
    assert!(response.ends_with(r#"{"status":"ok"}"#));
    stop.send(()).unwrap();
    timeout(LONG, served).await.unwrap().unwrap().unwrap();
    assert_eq!(fs::read(not_a_directory).unwrap(), b"unrelated contents");
}

#[tokio::test]
async fn a_connection_that_takes_nothing_is_closed() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let mailbox_id = client.mailbox_id(&cell).await;
    // Far more than any socket buffer holds.
    let largest = vec![7u8; cell.state.config.max_handshake_bytes];
    for _ in 0..40 {
        let (kind, bytes) = (ItemKind::Commit, largest.clone());
        let queued = service::mailbox::enqueue(&cell.state, mailbox_id, kind, None, bytes);
        queued.await.unwrap();
    }
    let (address, stop, serving) = served(&cell).await;
    let socket = TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(4096).unwrap();
    let socket = socket.connect(address).await.unwrap();
    let mut wire = follow(&cell, &client, socket).await;
    // Nothing is read until the server has had five times its patience.
    tokio::time::sleep(5 * STALLED_AFTER).await;
    // Then what was sent is read, and the connection ends: a server that
    // kept it would go on writing, and pinging, for as long as it is read.
    let mut piece = vec![0u8; 1 << 16];
    let ended = timeout(LONG, async {
        while let Ok(read) = wire.socket.read(&mut piece).await {
            if read == 0 {
                return;
            }
        }
    });
    ended.await.expect("the server closed the connection");
    stop.send(()).unwrap();
    timeout(LONG, serving).await.unwrap().unwrap().unwrap();
}

#[tokio::test]
async fn a_stream_that_is_read_stays_open() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let mailbox_id = client.mailbox_id(&cell).await;
    let (address, stop, serving) = served(&cell).await;
    let socket = TcpStream::connect(address).await.unwrap();
    let mut wire = follow(&cell, &client, socket).await;
    wire.until("\r\n\r\n").await;
    // Idle for longer than a write may wait: nothing is waiting to be
    // written, so nothing is timed, and the next item still comes.
    for (seq, bytes) in [(1, b"one"), (2, b"two")] {
        tokio::time::sleep(2 * STALLED_AFTER).await;
        service::mailbox::enqueue(
            &cell.state,
            mailbox_id,
            ItemKind::Message,
            None,
            bytes.to_vec(),
        )
        .await
        .unwrap();
        let chunk = wire.until("\n\r\n").await;
        assert!(
            chunk.contains(&format!(r#""type":"item","seq":{seq}"#)),
            "{chunk}"
        );
    }
    stop.send(()).unwrap();
    assert_eq!(wire.rest().await, "0\r\n\r\n");
    timeout(LONG, serving).await.unwrap().unwrap().unwrap();
}
