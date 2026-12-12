//! A one-request proxy for real cell tests: relay, lose or fault a selected
//! response to test recovery (docs/guidelines/app.md F3; roadmap tasks 02, 05).

use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

/// What passed through: the request line, the answer's status line and
/// body, and whether the answer was lost.
#[derive(Clone, Debug)]
pub struct Seen {
    pub request: String,
    pub status: String,
    pub creation_body: Option<Vec<u8>>,
    pub reach_body: Option<Vec<u8>>,
    /// Compare enrollment replays without retaining the package or offer body.
    pub request_digest: Option<[u8; 32]>,
    pub package_digests: Vec<[u8; 32]>,
    pub body: String,
    pub lost: bool,
    pub upload_offset: Option<u64>,
    pub range: Option<String>,
    pub signed: bool,
    /// Record only the bearer scheme, never the credential.
    pub agent_bearer: bool,
    /// A group message post's idempotency key and body digest, so a test
    /// can tell a byte-identical replay from new bytes.
    pub message_wire: Option<(String, [u8; 32])>,
    pub at: Instant,
}

/// A test-only response or intermediary behavior, scoped to a request prefix.
pub enum BlobFault {
    /// Relay this matching request normally, before a later queued fault.
    Pass,
    Refuse {
        status: u16,
        code: &'static str,
        retry_after: Option<u64>,
        after_forward: bool,
    },
    IgnoreRange,
    /// Signal when the exact request arrives, hold it, then lose its answer.
    HoldAndLose {
        arrived: Arc<Notify>,
        release: Arc<Notify>,
    },
    /// Signal when the exact request arrives, hold it, then relay its answer.
    Hold {
        arrived: Arc<Notify>,
        release: Arc<Notify>,
    },
    /// Signal when the exact request arrives, hold it, then refuse it
    /// without relaying it.
    HoldRefuse {
        arrived: Arc<Notify>,
        release: Arc<Notify>,
        status: u16,
        code: &'static str,
    },
    /// Relay the answer with its last body byte flipped: a range the relay
    /// (or anything between) changed. Logs no authorization or content.
    Corrupt,
}

type Faults = Mutex<VecDeque<(String, BlobFault)>>;

pub struct Proxy {
    pub base: String,
    pub seen: Arc<Mutex<Vec<Seen>>>,
    /// The answer to the next request whose line starts with this is lost.
    pub lose: Arc<Mutex<Option<String>>>,
    faults: Arc<Faults>,
}

impl Proxy {
    pub fn fault(&self, prefix: &str, fault: BlobFault) {
        self.faults
            .lock()
            .unwrap()
            .push_back((prefix.to_owned(), fault));
    }

    pub async fn start(upstream_port: u16) -> Proxy {
        Self::start_inner(upstream_port, false).await
    }

    /// Pass followed mailboxes through without collecting their response.
    pub async fn start_streaming_mailbox(upstream_port: u16) -> Proxy {
        Self::start_inner(upstream_port, true).await
    }

    async fn start_inner(upstream_port: u16, stream_mailbox: bool) -> Proxy {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let lose = Arc::new(Mutex::new(None::<String>));
        let (seen_task, lose_task) = (Arc::clone(&seen), Arc::clone(&lose));
        let faults = Arc::new(Faults::default());
        let fault_task = Arc::clone(&faults);
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let seen = Arc::clone(&seen_task);
                let lose = Arc::clone(&lose_task);
                let faults = Arc::clone(&fault_task);
                tokio::spawn(async move {
                    let _ = pass(client, upstream_port, seen, lose, faults, stream_mailbox).await;
                });
            }
        });
        Proxy {
            base,
            seen,
            lose,
            faults,
        }
    }
}

async fn pass(
    mut client: TcpStream,
    upstream_port: u16,
    seen: Arc<Mutex<Vec<Seen>>>,
    lose: Arc<Mutex<Option<String>>>,
    faults: Arc<Faults>,
    stream_mailbox: bool,
) -> io::Result<()> {
    let request = read_request(&mut client).await?;
    let end = find(&request, b"\r\n\r\n").ok_or(io::ErrorKind::InvalidData)?;
    let head = std::str::from_utf8(&request[..end]).map_err(|_| io::ErrorKind::InvalidData)?;
    let line = head.lines().next().unwrap_or_default().to_owned();
    if stream_mailbox
        && (line.starts_with("GET /v1/mailbox ") || line.starts_with("GET /v1/mailbox?"))
        && !line.contains("follow=false")
    {
        let mut upstream = send_upstream(upstream_port, head, &request[end + 4..]).await?;
        copy_bidirectional(&mut client, &mut upstream).await?;
        return Ok(());
    }
    let creation_body = line
        .starts_with("PUT /v1/groups/creation/")
        .then(|| request[end + 4..].to_vec());
    let reach_body = line
        .starts_with("PUT /v1/contact-reach/")
        .then(|| request[end + 4..].to_vec());
    let request_digest = (line.starts_with("POST /v1/devices ")
        || line.starts_with("PUT /v1/link-windows/"))
    .then(|| Sha256::digest(&request[end + 4..]).into());
    let package_digests = if line.starts_with("POST /v1/devices ")
        || (line.starts_with("PUT /v1/devices/") && line.contains("/key-packages "))
    {
        serde_json::from_slice::<serde_json::Value>(&request[end + 4..])
            .ok()
            .map(|body| {
                body["key_packages"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|value| value.as_str())
                    .map(|text| Sha256::digest(text.as_bytes()).into())
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let message_wire =
        (line.starts_with("POST /v1/groups/") && line.contains("/messages ")).then(|| {
            let key = header(head, "idempotency-key")
                .unwrap_or_default()
                .to_owned();
            (key, Sha256::digest(&request[end + 4..]).into())
        });
    let at = Instant::now();
    let fault = {
        let mut faults = faults.lock().unwrap();
        if faults
            .front()
            .is_some_and(|(prefix, _)| line.starts_with(prefix.as_str()))
        {
            faults.pop_front().map(|(_, fault)| fault)
        } else {
            None
        }
    };
    let held = matches!(fault, Some(BlobFault::HoldAndLose { .. }));
    let answer = match fault {
        Some(BlobFault::Refuse {
            status,
            code,
            retry_after,
            after_forward,
        }) => {
            if after_forward {
                forward(upstream_port, head, &request[end + 4..], false).await?;
            }
            refusal(status, code, retry_after)
        }
        Some(
            BlobFault::HoldAndLose { arrived, release } | BlobFault::Hold { arrived, release },
        ) => {
            arrived.notify_one();
            release.notified().await;
            forward(upstream_port, head, &request[end + 4..], false).await?
        }
        Some(BlobFault::HoldRefuse {
            arrived,
            release,
            status,
            code,
        }) => {
            arrived.notify_one();
            release.notified().await;
            refusal(status, code, None)
        }
        Some(BlobFault::Corrupt) => {
            let mut answer = forward(upstream_port, head, &request[end + 4..], false).await?;
            if let Some(last) = answer.last_mut() {
                *last ^= 1;
            }
            answer
        }
        fault => {
            forward(
                upstream_port,
                head,
                &request[end + 4..],
                matches!(fault, Some(BlobFault::IgnoreRange)),
            )
            .await?
        }
    };
    let end = find(&answer, b"\r\n\r\n").ok_or(io::ErrorKind::InvalidData)?;
    let answer_head = String::from_utf8_lossy(&answer[..end]);
    let status = answer_head.lines().next().unwrap_or_default().to_owned();
    let body = if header(&answer_head, "content-type") == Some("application/octet-stream") {
        String::new()
    } else {
        String::from_utf8_lossy(&answer[end + 4..]).into_owned()
    };
    let lost = held || {
        let mut lose = lose.lock().unwrap();
        let hit = lose.as_ref().is_some_and(|prefix| line.starts_with(prefix));
        if hit {
            *lose = None;
        }
        hit
    };
    seen.lock().unwrap().push(Seen {
        request: line,
        creation_body,
        reach_body,
        request_digest,
        package_digests,
        status,
        body,
        lost,
        upload_offset: header(head, "upload-offset").and_then(|value| value.parse().ok()),
        range: header(head, "range").map(str::to_owned),
        signed: header(head, "signature").is_some(),
        agent_bearer: header(head, "authorization")
            .is_some_and(|value| value.starts_with("Bearer flare_")),
        message_wire,
        at,
    });
    if !lost {
        client.write_all(&answer).await?;
    }
    client.shutdown().await
}

// Only headers are text. Preserve the ciphertext (and all other bodies)
// byte for byte; a HEAD reply ends with its headers even if it states length.
async fn forward(port: u16, head: &str, body: &[u8], ignore_range: bool) -> io::Result<Vec<u8>> {
    let filtered;
    let forwarded = if ignore_range {
        filtered = head
            .split("\r\n")
            .filter(|line| header(line, "range").is_none())
            .collect::<Vec<_>>()
            .join("\r\n");
        &filtered
    } else {
        head
    };
    let mut upstream = send_upstream(port, forwarded, body).await?;
    let mut answer = Vec::new();
    upstream.read_to_end(&mut answer).await?;
    Ok(answer)
}

async fn send_upstream(port: u16, head: &str, body: &[u8]) -> io::Result<TcpStream> {
    let mut upstream = TcpStream::connect(("127.0.0.1", port)).await?;
    upstream.write_all(head.as_bytes()).await?;
    upstream.write_all(b"\r\nConnection: close\r\n\r\n").await?;
    upstream.write_all(body).await?;
    Ok(upstream)
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

fn refusal(status: u16, code: &str, retry_after: Option<u64>) -> Vec<u8> {
    let body = format!(r#"{{"code":"{code}"}}"#);
    let wait = retry_after.map_or(String::new(), |secs| format!("Retry-After: {secs}\r\n"));
    format!(
        "HTTP/1.1 {status} Fixture\r\nConnection: close\r\n\
         Content-Type: application/problem+json\r\nContent-Length: {}\r\n{wait}\r\n{body}",
        body.len(),
    )
    .into_bytes()
}

/// Reads one request: its head, then as many body bytes as it declares.
async fn read_request(client: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let read = client.read(&mut chunk).await?;
        if read == 0 {
            return Ok(bytes);
        }
        bytes.extend_from_slice(&chunk[..read]);
        if let Some(end) = find(&bytes, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&bytes[..end]).to_lowercase();
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            while bytes.len() < end + 4 + length {
                let read = client.read(&mut chunk).await?;
                if read == 0 {
                    break;
                }
                bytes.extend_from_slice(&chunk[..read]);
            }
            return Ok(bytes);
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}
