//! Refusals against a real cell: a refusal carries the cell's code and wait,
//! and a send the cell refused for now goes when the wait ends with nothing
//! else waking the loop (docs/guidelines/app.md F3; docs/guidelines/delivery.md
//! D9; docs/guidelines/keys.md K1; backend task 27; roadmap task 02).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ed25519_dalek::SigningKey;
use flare_core::CellAddr;
use flare_core::invite::{self, Code};
use flare_core::net::{Client, NetError, Signer};
use flare_core::outcome::{ConnectionState, Event, MessageState};
use flare_core::tokens::ContactToken;
use reqwest::Method;
use support::people::{connect, create_account, has_message, invite_link, make_account, send};
use support::{Cell, Device};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::Instant;

#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_carries_its_code_and_wait() {
    let cell = Cell::start().await;
    let ben = make_account(&cell, "Ben").await;
    let Code::Contact { token, .. } = invite::read(&invite_link(&ben.core, false).await) else {
        panic!("Ben's contact token");
    };
    let client = Client::new(cell.addr.clone()).unwrap();
    let text = token.text();
    let path = "/v1/key-packages/claim";
    for _ in 0..30 {
        client
            .bearer(Method::POST, path, &text, None, &[])
            .await
            .expect("claim within the burst");
    }
    let Err(error) = client.bearer(Method::POST, path, &text, None, &[]).await else {
        panic!("a claim beyond the burst must be refused");
    };
    assert!(error.is(429, "rate_limited"));
    assert_eq!(error.code(), Some("rate_limited"));
    assert!(matches!(error.retry_after(), Some(1 | 2)));

    let unknown = ContactToken::generate(&cell.addr.host).text();
    let Err(error) = client.bearer(Method::POST, path, &unknown, None, &[]).await else {
        panic!("an unknown token must be refused");
    };
    assert_eq!(
        error,
        NetError::Refused {
            status: 401,
            code: Some("contact_token".to_owned()),
            retry_after: None,
        }
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_real_cell_rate_limit_does_not_stall_the_chat() {
    let cell = Cell::start().await;
    let ana = make_account(&cell, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    let (ana_chat, ben_chat) = connect(&ana, &ben).await;
    for i in 0..130 {
        send(&ana.core, &ana_chat, &format!("m{i}")).await;
    }
    let finished_queueing = Instant::now();
    has_message(&ben.core, &ben_chat, "m129", MessageState::Received).await;
    has_message(&ana.core, &ana_chat, "m129", MessageState::Sent).await;
    eprintln!(
        "real cell: last of 130 messages landed {:?} after queueing",
        finished_queueing.elapsed()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_send_refused_for_now_goes_when_the_wait_ends() {
    let cell = Cell::start().await;
    let proxy = SendGate::start(&cell).await;
    let install = Device::new(&proxy.addr);
    let ana = install.start();
    let ben = make_account(&cell, "Ben").await;
    create_account(&ana.core, "Ana").await;
    let (ana_chat, ben_chat) = connect(&ana, &ben).await;
    for (status, header, minimum, message) in [
        (
            "429 Too Many Requests",
            "Retry-After: 2\r\n",
            2,
            "after rate limit",
        ),
        ("503 Service Unavailable", "", 5, "after busy cell"),
    ] {
        let connections_before = ana
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| matches!(event, Event::Connection(ConnectionState::Online)))
            .count();
        assert_eq!(connections_before, 1);
        {
            let mut gate = proxy.state.lock().unwrap();
            gate.refusal = Some((status, header));
            gate.attempts.clear();
        }
        send(&ana.core, &ana_chat, message).await;
        // No wake call, no further send and no mailbox item until the retry
        // itself reaches the cell. The mailbox stream goes through unchanged.
        has_message(&ben.core, &ben_chat, message, MessageState::Received).await;
        has_message(&ana.core, &ana_chat, message, MessageState::Sent).await;
        let attempts = &proxy.state.lock().unwrap().attempts;
        assert_eq!(attempts.len(), 2, "one refusal, one retry for {status}");
        let wait = attempts[1] - attempts[0];
        assert!(
            wait >= Duration::from_secs(minimum),
            "{status} retried too early: {wait:?}"
        );
        eprintln!("{status}: waited {wait:?} before the next send (minimum {minimum}s)");
        let connections_after = ana
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| matches!(event, Event::Connection(ConnectionState::Online)))
            .count();
        assert_eq!(connections_after, connections_before, "no reconnect");
    }
}

#[tokio::test]
async fn a_truncated_body_keeps_refusal_headers_but_cannot_succeed() {
    tokio::time::timeout(Duration::from_secs(3), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let fixture = tokio::spawn(async move {
            for status in ["429 Too Many Requests", "200 OK"] {
                let (mut socket, _) = listener.accept().await.unwrap();
                read_head(&mut socket).await.unwrap();
                // Even a complete JSON prefix is not a complete HTTP body.
                let body = r#"{"code":"rate_limited"}"#;
                let response = format!(
                    "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/problem+json\r\nRetry-After: 37\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len() + 1,
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                socket.shutdown().await.unwrap();
            }
        });
        let client = Client::new(CellAddr {
            host: addr.to_string(),
            base: format!("http://{addr}"),
        })
        .unwrap();

        assert_eq!(
            client
                .bearer(Method::GET, "/refused", "test", None, &[])
                .await
                .err(),
            Some(NetError::Refused {
                status: 429,
                code: None,
                retry_after: Some(37),
            })
        );
        assert_eq!(
            client.get("/success").await.err(),
            Some(NetError::Unreachable)
        );
        fixture.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_fresh_nonce_401_retries_once_when_date_corrects_the_signature() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let fixture = tokio::spawn(async move {
        let (mut challenge, _) = listener.accept().await.unwrap();
        let head = read_head(&mut challenge).await.unwrap();
        assert!(head.starts_with(b"POST /v1/auth/challenges "));
        respond(&mut challenge, "201 Created", "", r#"{"nonce":"first"}"#)
            .await
            .unwrap();

        let (mut first, _) = listener.accept().await.unwrap();
        let uncorrected = created(&read_head(&mut first).await.unwrap());
        let headers = "Date: Sun, 06 Nov 1994 08:49:37 GMT\r\nFlare-Nonce: second\r\nContent-Type: application/problem+json\r\n";
        respond(
            &mut first,
            "401 Unauthorized",
            headers,
            r#"{"code":"signature"}"#,
        )
        .await
        .unwrap();

        let (mut retry, _) = listener.accept().await.unwrap();
        let corrected = created(&read_head(&mut retry).await.unwrap());
        let device_now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert!(uncorrected.abs_diff(device_now) <= 2);
        assert!(corrected.abs_diff(784_111_777) <= 1);
        respond(&mut retry, "200 OK", "", "{}").await.unwrap();
    });
    let client = Client::new(CellAddr {
        host: addr.to_string(),
        base: format!("http://{addr}"),
    })
    .unwrap();
    let key = SigningKey::from_bytes(&[1; 32]);
    let signer = Signer {
        key: &key,
        keyid: "device",
    };
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        client.signed(&signer, Method::GET, "/signed", None, &[]),
    )
    .await;
    assert_eq!(result.unwrap().unwrap().status, 200);
    fixture.await.unwrap();
}

fn created(request: &[u8]) -> u64 {
    let head = std::str::from_utf8(request).unwrap();
    let (_, value) = head.split_once(";created=").unwrap();
    value.split(';').next().unwrap().parse().unwrap()
}

#[derive(Default)]
struct GateState {
    refusal: Option<(&'static str, &'static str)>,
    attempts: Vec<Instant>,
}

struct SendGate {
    addr: CellAddr,
    state: Arc<Mutex<GateState>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for SendGate {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl SendGate {
    async fn start(cell: &Cell) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = CellAddr {
            host: cell.addr.host.clone(),
            base: format!("http://{}", listener.local_addr().unwrap()),
        };
        let state = Arc::new(Mutex::new(GateState::default()));
        let gate = Arc::clone(&state);
        let port = cell.port;
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let gate = Arc::clone(&gate);
                tokio::spawn(relay(stream, port, gate));
            }
        });
        Self { addr, state, task }
    }
}

async fn relay(
    mut downstream: TcpStream,
    port: u16,
    gate: Arc<Mutex<GateState>>,
) -> io::Result<()> {
    let head = read_head(&mut downstream).await?;
    let line = head.split(|&byte| byte == b'\r').next().unwrap_or_default();
    let refusal = if line.starts_with(b"POST /v1/groups/") && line.ends_with(b"/messages HTTP/1.1")
    {
        let mut gate = gate.lock().unwrap();
        gate.attempts.push(Instant::now());
        gate.refusal.take()
    } else {
        None
    };
    if let Some((status, headers)) = refusal {
        return respond(&mut downstream, status, headers, "{}").await;
    }

    // Close after this request so pooled connections re-enter the gate. An
    // open mailbox is still streamed unchanged until it ends on its own.
    let mut upstream = TcpStream::connect(("127.0.0.1", port)).await?;
    let line_end = line.len() + 2;
    upstream.write_all(&head[..line_end]).await?;
    upstream.write_all(b"Connection: close\r\n").await?;
    upstream.write_all(&head[line_end..]).await?;
    tokio::io::copy_bidirectional(&mut downstream, &mut upstream).await?;
    Ok(())
}

async fn read_head(socket: &mut TcpStream) -> io::Result<Vec<u8>> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(socket.read_u8().await?);
    }
    Ok(head)
}

async fn respond(
    socket: &mut TcpStream,
    status: &str,
    headers: &str,
    body: &str,
) -> io::Result<()> {
    socket.write_all(format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n{body}", body.len()).as_bytes()).await?;
    socket.shutdown().await
}
