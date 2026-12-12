//! Native revocation barriers and absolute consent expiry
//! (docs/guidelines/envelopes.md E11; docs/guidelines/release.md R9).
//! Deterministic registry operations with a pending transport poll.

#![allow(clippy::expect_used, clippy::panic)]

use super::*;
use crate::previews::fetch::{self, BoxFuture, Io, Network, Refused};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::AtomicUsize;

fn ticket(id: &str, revision: u64, cancel: &Arc<Notify>) -> Ticket {
    Ticket {
        id: id.into(),
        net: Weak::new(),
        chat_id: "chat".into(),
        revision,
        source: "https://news.flare-fixture.net/today".into(),
        format: None,
        occurrence: 0,
        destination: "https://news.flare-fixture.net/today".into(),
        target: super::super::policy::eligible("https://news.flare-fixture.net/today")
            .expect("target"),
        since: Instant::now(),
        stage: Stage::Fetching(Arc::clone(cancel)),
    }
}

#[tokio::test]
async fn offer_withdrawal_wakes_fetches_and_invalidates_a_positive_epoch() {
    let previews = Previews::default();
    let cancel = Arc::new(Notify::new());
    previews.held().push(ticket("old", 1, &cancel));
    previews.record_offer(true, true);
    let before = previews.epoch();
    previews.record_offer(false, false);
    tokio::time::timeout(Duration::from_secs(1), cancel.notified())
        .await
        .expect("withdrawal wakes body read");
    let mut ran = false;
    assert!(!previews.while_fetching("old", &cancel, &mut || ran = true));
    assert!(!ran);
    previews.record_offer(true, true);
    previews.sealing(|epoch, media| {
        assert_ne!(before, epoch, "a later true never revives old consent");
        assert!(media);
    });
}

#[test]
fn a_saved_revision_revokes_only_older_tickets() {
    let previews = Previews::default();
    let cancel = Arc::new(Notify::new());
    previews
        .held()
        .extend([ticket("old", 1, &cancel), ticket("current", 2, &cancel)]);
    previews.write_then_revoke("chat", || 2, |revision| Some(*revision));
    assert!(!previews.while_fetching("old", &cancel, &mut || panic!("stale fetch")));
    assert!(previews.while_fetching("current", &cancel, &mut || {}));
    previews.write_then_revoke("chat", || (), |_| None);
    assert!(
        previews.while_fetching("current", &cancel, &mut || {}),
        "failed writes keep current consent"
    );
}

struct DeferredConnect {
    entered: Notify,
    release: Notify,
    contacts: AtomicUsize,
}

impl Network for DeferredConnect {
    fn resolve<'a>(&'a self, _: &'a str) -> BoxFuture<'a, io::Result<Vec<IpAddr>>> {
        Box::pin(async { Ok(vec!["93.184.215.14".parse().expect("public")]) })
    }
    fn connect<'a>(&'a self, _: SocketAddr, _: &'a str) -> BoxFuture<'a, io::Result<Box<dyn Io>>> {
        Box::pin(async move {
            self.entered.notify_one();
            self.release.notified().await;
            self.contacts.fetch_add(1, Ordering::SeqCst);
            Err(io::Error::other("must not contact after barrier"))
        })
    }
}

#[tokio::test]
async fn plain_send_barrier_blocks_later_transport_polls() {
    let previews = Previews::default();
    let cancel = Arc::new(Notify::new());
    let ticket = ticket("fetch", 1, &cancel);
    let target = ticket.target.clone();
    let deadline = ticket.deadline();
    previews.held().push(ticket);
    let network = DeferredConnect {
        entered: Notify::new(),
        release: Notify::new(),
        contacts: AtomicUsize::new(0),
    };
    let live = |step: &mut dyn FnMut()| previews.while_fetching("fetch", &cancel, step);
    let request = fetch::fetch(&network, &target, deadline, &live);
    tokio::pin!(request);
    tokio::select! {
        biased;
        result = &mut request => panic!("connection should wait: {result:?}"),
        () = network.entered.notified() => {}
    }
    let queued = previews.revoke_then("chat", || true);
    assert!(queued);
    network.release.notify_one();
    assert_eq!(request.await, Err(Refused::Stopped));
    assert_eq!(network.contacts.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn consent_expiry_stops_the_connection_before_the_transport_cap() {
    let network = DeferredConnect {
        entered: Notify::new(),
        release: Notify::new(),
        contacts: AtomicUsize::new(0),
    };
    let target =
        super::super::policy::eligible("https://news.flare-fixture.net/today").expect("target");
    let deadline = Instant::now() + Duration::from_millis(10);
    let live = |step: &mut dyn FnMut()| {
        step();
        true
    };
    assert_eq!(
        fetch::fetch(&network, &target, deadline, &live).await,
        Err(Refused::Timeout)
    );
    assert_eq!(Instant::now(), deadline);
    assert_eq!(network.contacts.load(Ordering::SeqCst), 0);
    let expired = Instant::now() - Duration::from_secs(1);
    assert_eq!(
        fetch::fetch(&network, &target, expired, &live).await,
        Err(Refused::Timeout)
    );
}
