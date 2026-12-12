//! A working mailbox stays connected during send and metadata outages
//! (docs/guidelines/delivery.md D6, D7, D17; docs/guidelines/app.md F6).

#![allow(clippy::unwrap_used)]

mod support;

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use flare_core::outcome::{ConnectionState, MessageState};
use support::people::{connect, create_account, has_message, make_account, send};
use support::{Cell, Device, eventually};
use tokio::io::{self as aio, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

#[derive(Default)]
struct Faults {
    sending: AtomicBool,
    refused: AtomicUsize,
    description: AtomicBool,
}

#[tokio::test(flavor = "multi_thread")]
async fn a_healthy_mailbox_receives_while_posts_and_metadata_fail() {
    let cell = Cell::start().await;
    let mut ana = Device::new(&cell.addr);
    let running = ana.start();
    create_account(&running.core, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    let (ana_chat, ben_chat) = connect(&running, &ben).await;
    running.stop().await;

    let (offline, _) = ana.open();
    send(&offline, &ana_chat, "queued before reconnect").await;
    drop(offline);

    let faults = Arc::new(Faults::default());
    faults.sending.store(true, Ordering::Relaxed);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    ana.addr.base = format!("http://{}", listener.local_addr().unwrap());
    let held = Arc::clone(&faults);
    let proxy = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(relay(socket, cell.port, Arc::clone(&held)));
        }
    });
    let running = ana.start();
    eventually(
        "Ana follows after a failed initial POST with metadata still stalled",
        || async {
            (running.core.connection().state == ConnectionState::Online
                && faults.description.load(Ordering::Relaxed)
                && faults.refused.load(Ordering::Relaxed) > 0)
                .then_some(())
        },
    )
    .await;
    send(&ben.core, &ben_chat, "the mailbox is still live").await;
    has_message(
        &running.core,
        &ana_chat,
        "the mailbox is still live",
        MessageState::Received,
    )
    .await;
    assert!(running.core.sending(&ana_chat).await);
    faults.sending.store(false, Ordering::Relaxed);
    has_message(
        &ben.core,
        &ben_chat,
        "queued before reconnect",
        MessageState::Received,
    )
    .await;
    assert_eq!(running.core.connection().state, ConnectionState::Online);
    proxy.abort();
}

async fn relay(client: TcpStream, port: u16, faults: Arc<Faults>) -> io::Result<()> {
    let mut client = BufReader::new(client);
    let mut request = String::new();
    client.read_line(&mut request).await?;
    let mut head = request.clone();
    let mut length = 0;
    loop {
        let mut line = String::new();
        if client.read_line(&mut line).await? == 0 || line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("connection") {
                continue;
            }
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().map_err(io::Error::other)?;
            }
        }
        head.push_str(&line);
    }
    if request.starts_with("GET /v1/cell ") {
        faults.description.store(true, Ordering::Relaxed);
        aio::copy(&mut client, &mut aio::sink()).await?;
    } else if request.starts_with("POST /v1/groups/")
        && request.contains("/messages ")
        && faults.sending.load(Ordering::Relaxed)
    {
        aio::copy(&mut (&mut client).take(length), &mut aio::sink()).await?;
        faults.refused.fetch_add(1, Ordering::Relaxed);
        client
            .get_mut()
            .write_all(
                b"HTTP/1.1 408 Request Timeout\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await?;
    } else {
        let mut upstream = TcpStream::connect(("127.0.0.1", port)).await?;
        head.push_str("Connection: close\r\n\r\n");
        upstream.write_all(head.as_bytes()).await?;
        aio::copy_bidirectional(&mut client, &mut upstream).await?;
    }
    Ok(())
}
