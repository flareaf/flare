//! Loopback UnifiedPush receiver (docs/guidelines/push.md P1, P3, P6).

use std::sync::Arc;
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

pub struct Distributor {
    pub url: String,
    posts: Arc<AtomicUsize>,
    status: Arc<AtomicU16>,
    task: JoinHandle<()>,
}

impl Distributor {
    pub async fn start(path: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}{path}", listener.local_addr().unwrap());
        let posts = Arc::new(AtomicUsize::new(0));
        let status = Arc::new(AtomicU16::new(200));
        let (counter, answer, path) = (Arc::clone(&posts), Arc::clone(&status), path.to_owned());
        let task = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                if respond(socket, &path, answer.load(Ordering::SeqCst)).await == Ok(true) {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
            }
        });
        Self {
            url,
            posts,
            status,
            task,
        }
    }

    pub fn answer(&self, status: u16) {
        self.status.store(status, Ordering::SeqCst);
    }

    pub fn posts(&self) -> usize {
        self.posts.load(Ordering::SeqCst)
    }
}

impl Drop for Distributor {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn respond(socket: TcpStream, path: &str, status: u16) -> Result<bool, std::io::ErrorKind> {
    let mut socket = BufReader::new(socket);
    let mut line = String::new();
    socket.read_line(&mut line).await.map_err(|e| e.kind())?;
    let post = line.split_ascii_whitespace().take(2).eq(["POST", path]);
    let mut length = None;
    loop {
        line.clear();
        if socket.read_line(&mut line).await.map_err(|e| e.kind())? == 0 {
            return Ok(false);
        }
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse::<usize>().ok();
        }
    }
    let mut body = [0; 4];
    let wake = post
        && length == Some(body.len())
        && socket.read_exact(&mut body).await.is_ok()
        && &body == b"wake";
    let status = match (wake, status) {
        (true, 200) => "200 OK",
        (true, 404) => "404 Not Found",
        _ => "400 Bad Request",
    };
    let reply = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    socket
        .get_mut()
        .write_all(reply.as_bytes())
        .await
        .map_err(|e| e.kind())?;
    Ok(wake)
}
