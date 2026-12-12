//! A loopback provider behind the actual cell's signed TURN operation
//! (delivery.md D14; app.md F3, F5).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use super::Cell;

pub struct Stub {
    url: String,
    hits: Arc<AtomicUsize>,
    unavailable: Arc<AtomicBool>,
    task: JoinHandle<()>,
}

impl Stub {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let unavailable = Arc::new(AtomicBool::new(false));
        let count = Arc::clone(&hits);
        let down = Arc::clone(&unavailable);
        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                respond(&mut stream, &count, &down).await.unwrap();
            }
        });
        Self {
            url,
            hits,
            unavailable,
            task,
        }
    }

    pub async fn cell(&self) -> Cell {
        Cell::start_with(&[
            ("FLARE_TURN_KEY_ID", "synthetic-key"),
            ("FLARE_TURN_API_TOKEN", "synthetic-token"),
            ("FLARE_TURN_URL", &self.url),
        ])
        .await
    }

    pub fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    pub fn set_unavailable(&self, down: bool) {
        self.unavailable.store(down, Ordering::SeqCst);
    }
}

impl Drop for Stub {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn respond(
    stream: &mut TcpStream,
    hits: &AtomicUsize,
    unavailable: &AtomicBool,
) -> std::io::Result<()> {
    let mut bytes = [0u8; 8192];
    let mut read = 0;
    loop {
        let n = stream.read(&mut bytes[read..]).await?;
        assert!(n != 0, "complete provider request");
        read += n;
        if let Some(at) = bytes[..read]
            .windows(4)
            .position(|candidate| candidate == b"\r\n\r\n")
        {
            let head = std::str::from_utf8(&bytes[..at]).unwrap();
            assert!(head.starts_with(
                "POST /v1/turn/keys/synthetic-key/credentials/generate-ice-servers HTTP/1.1\r\n"
            ));
            let length = head
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .map_or(0, |(_, raw)| raw.trim().parse::<usize>().unwrap());
            if read >= at + 4 + length {
                break;
            }
        }
        assert!(read < bytes.len(), "bounded provider request");
    }
    let mint = hits.fetch_add(1, Ordering::SeqCst) + 1;
    let (status, body) = if unavailable.load(Ordering::SeqCst) {
        ("503 Service Unavailable", "{}".to_owned())
    } else {
        ("201 Created", json!({"iceServers": [
            {"urls": ["stun:relay.test:3478"]},
            {"urls": ["turn:relay.test:3478?transport=udp", "turns:relay.test:443?transport=tcp"],
            "username": format!("fixture-user-{mint}"), "credential": format!("fixture-secret-{mint}")}
        ]}).to_string())
    };
    stream.write_all(format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await
}
