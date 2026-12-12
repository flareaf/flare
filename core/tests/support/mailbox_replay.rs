//! Replay an item captured from a real signed drain as a buffered followed
//! item (docs/guidelines/delivery.md D2, D6, D18; roadmap task 03).

use std::io;

use tokio::io::{self as aio, AsyncBufReadExt, AsyncWriteExt, BufStream};
use tokio::net::{TcpListener, TcpStream};

/// Replay the oldest captured item only. All non-followed requests, notably
/// the signed ack for that item, go through the original proxy to the cell.
pub async fn start(base: &str, captured: &str, since: u64) -> String {
    let item = captured
        .lines()
        .find(|line| {
            serde_json::from_str::<serde_json::Value>(line)
                .ok()
                .is_some_and(|value| {
                    value["type"] == "item" && value["seq"].as_u64().is_some_and(|seq| seq < since)
                })
        })
        .expect("the real drain captured an item older than its final cursor");
    let line = format!("{item}\n");
    let answer = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{line}\r\n",
        line.len()
    );
    let addr = base
        .strip_prefix("http://")
        .unwrap()
        .parse::<std::net::SocketAddr>()
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(relay(stream, addr, answer.clone()));
        }
    });
    base
}

async fn relay(
    stream: TcpStream,
    upstream: std::net::SocketAddr,
    answer: String,
) -> io::Result<()> {
    let mut stream = BufStream::new(stream);
    let mut request = String::new();
    stream.read_line(&mut request).await?;
    if request.starts_with("GET /v1/mailbox") && !request.contains("follow=false") {
        stream.write_all(answer.as_bytes()).await?;
        stream.flush().await?;
        // Keep the fake followed response open without issuing more items.
        aio::copy(&mut stream, &mut aio::sink()).await?;
    } else {
        let mut upstream = TcpStream::connect(upstream).await?;
        upstream.write_all(request.as_bytes()).await?;
        aio::copy_bidirectional(&mut stream, &mut upstream).await?;
    }
    Ok(())
}
