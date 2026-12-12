//! Hold a real key-package claim while its local group starts leaving
//! (docs/guidelines/envelopes.md E2; docs/guidelines/delivery.md D15–D17).

use std::io;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, oneshot};

use super::*;

#[tokio::test]
async fn a_pending_claim_cannot_queue_an_add_after_leave() {
    let cell = Cell::start().await;
    let ann = support::people::make_account(&cell, "Ann").await;
    let dee = support::people::make_account(&cell, "Dee").await;
    let mut ben_device = Device::new(&cell.addr);
    let ben = ben_device.start();
    create_account(&ben.core, "Ben").await;
    connect(&ann, &ben).await;
    connect(&ben, &dee).await;
    let ben_id = reachable(&ann.core, "Ben").await;
    let dee_id = reachable(&ben.core, "Dee").await;
    let ann_group = create(&ann.core, "Launch crew", &[ben_id], false).await;
    let ben_group = joined(&ben.core, "Launch crew", 2).await.id;
    ben.stop().await;

    // The inner proxy closes each HTTP connection, so the gate sees each new
    // request line without changing the signed Host or bearer credentials.
    let proxy = support::proxy::Proxy::start(cell.port).await;
    let upstream = proxy.base.strip_prefix("http://").unwrap();
    let (address, held, release, listener) = hold_next_claim(upstream.to_owned()).await;
    ben_device.addr.base = address;
    let (core, _) = ben_device.open();
    let adding = {
        let core = core.clone();
        let group = ben_group.clone();
        tokio::spawn(async move { core.add_members(&group, &[dee_id]).await })
    };
    tokio::time::timeout(Duration::from_secs(10), held)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(core.leave_group(&ben_group).await, GroupChange::Pending);
    assert_eq!(
        summary(&core, &ben_group).await.unwrap().state,
        ChatState::Leaving
    );
    release.send(()).unwrap();
    assert_eq!(adding.await.unwrap(), GroupChange::NotAllowed);
    drop(core);
    listener.abort();

    ben_device.addr = cell.addr.clone();
    let ben = ben_device.start();
    eventually("Ben leaves", || async {
        summary(&ben.core, &ben_group)
            .await
            .filter(|row| row.state == ChatState::Removed)
    })
    .await;
    assert_eq!(joined(&ann.core, "Launch crew", 1).await.id, ann_group);
    assert!(chat_named(&dee.core, "Launch crew").await.is_none());
}

type Gate = Arc<Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>>;

async fn hold_next_claim(
    upstream: String,
) -> (
    String,
    oneshot::Receiver<()>,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let (announce, held) = oneshot::channel();
    let (release, wait) = oneshot::channel();
    let gate = Arc::new(Mutex::new(Some((announce, wait))));
    let task = tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let upstream = upstream.clone();
            let gate = Arc::clone(&gate);
            tokio::spawn(async move {
                let _ = pass(client, &upstream, &gate).await;
            });
        }
    });
    (address, held, release, task)
}

async fn pass(mut client: TcpStream, upstream: &str, gate: &Gate) -> io::Result<()> {
    let mut head = Vec::new();
    let mut bytes = [0; 4096];
    while !head.contains(&b'\n') {
        let n = client.read(&mut bytes).await?;
        if n == 0 {
            return Ok(());
        }
        head.extend_from_slice(&bytes[..n]);
    }
    if head.starts_with(b"POST /v1/key-packages/claim HTTP/") {
        let hold = gate.lock().await.take();
        if let Some((announce, release)) = hold {
            let _ = announce.send(());
            let _ = release.await;
        }
    }
    let mut upstream = TcpStream::connect(upstream).await?;
    upstream.write_all(&head).await?;
    tokio::io::copy_bidirectional(&mut client, &mut upstream).await?;
    Ok(())
}
