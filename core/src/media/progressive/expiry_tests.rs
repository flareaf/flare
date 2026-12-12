//! An idle lease ends on its own timer, on tokio's paused test clock
//! (docs/guidelines/app.md F8; delivery.md D13).

#![allow(clippy::unwrap_used)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ed25519_dalek::SigningKey;
use tokio::time::Instant;
use zeroize::Zeroizing;

use super::super::attempt::Opening;
use super::super::{FileKey, IDLE, Lease, Leases, Transfer, View};
use crate::blob::padme::sealed_len;
use crate::blob::segments::{Commitments, group_count};
use crate::net::CellAddr;
use crate::session::Net;

/// A live lease, its attempt holding the row's Play demand.
fn leased(leases: &Leases) -> ([u8; 32], FileKey, tokio::sync::watch::Receiver<bool>) {
    let net = Arc::new(
        Net::new(
            CellAddr::https("cell.test"),
            SigningKey::from_bytes(&[7; 32]),
            None,
        )
        .unwrap(),
    );
    let key = FileKey {
        chat_id: "chat".to_owned(),
        message_id: "message".to_owned(),
        index: 0,
        digest: [1; 32],
    };
    let opening = Opening {
        key: key.clone(),
        net: Arc::clone(&net),
        transfer_id: Some("t1".to_owned()),
        retry: false,
        lease: true,
    };
    let (seq, _, _) = leases.register("a1", opening).unwrap();
    leases.set_demand(seq);
    let total = sealed_len(100);
    let count = usize::try_from(group_count(total)).unwrap();
    let view = View {
        file: key.clone(),
        mls_group_id: vec![2],
        net,
        transfer_id: "t1".to_owned(),
        path: PathBuf::from("/nowhere/t1.sealed"),
        key: Zeroizing::new([3; 32]),
        commitments: Commitments::from_stored(vec![0; 32 * count], total).unwrap(),
        plain_len: 100,
        transfer: Arc::new(Transfer::default()),
        in_flight: Arc::default(),
        attempt: seq,
        revoked: Arc::default(),
    };
    let revoked = view.revoked.subscribe();
    let id = [9; 32];
    leases.state.lock().unwrap().lease = Some(Lease {
        id,
        view,
        used: Instant::now(),
    });
    (id, key, revoked)
}

#[tokio::test(start_paused = true)]
async fn an_unused_lease_expires_without_another_request() {
    let leases = Arc::new(Leases::default());
    let (id, key, revoked) = leased(&leases);
    let watched = revoked.clone();
    let timer = {
        let leases = Arc::clone(&leases);
        tokio::spawn(async move { leases.idle_out(id, revoked).await })
    };
    tokio::time::sleep(IDLE - Duration::from_secs(1)).await;
    assert!(!timer.is_finished(), "still inside its two minutes");
    assert!(leases.state.lock().unwrap().lease.is_some());
    // A read now moves the deadline on.
    leases.state.lock().unwrap().lease.as_mut().unwrap().used = Instant::now();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!timer.is_finished(), "a read moved the deadline");
    tokio::time::sleep(IDLE).await;
    // Revoked by the timer alone, its reads woken, its demand handed back
    // for lowering, and its attempt no longer holding it.
    assert!(timer.await.unwrap() == Some(key.clone()));
    assert!(leases.state.lock().unwrap().lease.is_none());
    assert!(*watched.borrow());
    assert!(!leases.holds_demand(&key));
}

#[tokio::test(start_paused = true)]
async fn an_ended_lease_stops_its_timer() {
    let leases = Arc::new(Leases::default());
    let (id, _, revoked) = leased(&leases);
    let timer = {
        let leases = Arc::clone(&leases);
        tokio::spawn(async move { leases.idle_out(id, revoked).await })
    };
    tokio::time::sleep(Duration::from_secs(1)).await;
    let (ended, _) = leases.end("a1");
    assert!(ended);
    // Done at once, with nothing left for it to lower.
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert!(timer.is_finished());
    assert!(timer.await.unwrap().is_none());
}
