//! The description requests: off the loop, never dropped while one runs,
//! retried with a capped backoff until media is set
//! (docs/guidelines/mirror.md M5).

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use tokio::time::{MissedTickBehavior, interval_at, timeout};

use super::*;

const FIRST: Duration = Duration::from_millis(20);
const CAP: Duration = Duration::from_millis(80);

/// A request that counts itself and takes `took` to fail.
fn request(started: &Arc<AtomicU32>, took: Duration) -> impl Future<Output = ()> + Send + 'static {
    let started = Arc::clone(started);
    async move {
        started.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(took).await;
    }
}

/// A loop ticking every 100 ms keeps its pace while the description
/// takes 5 s, and a second request waits for the first instead of
/// piling up.
#[tokio::test]
async fn a_slow_description_never_holds_the_loop() {
    let started = Arc::new(AtomicU32::new(0));
    let mut describe = Describe::default();
    let tick = Duration::from_millis(100);
    let mut ticks = interval_at(Instant::now() + tick, tick);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let begin = Instant::now();
    let mut last_write = begin;
    for _ in 0..10 {
        describe.ask_with(request(&started, Duration::from_secs(5)));
        ticks.tick().await;
        assert!(last_write.elapsed() < tick * 3, "a write was late");
        last_write = Instant::now();
    }
    assert_eq!(started.load(Ordering::SeqCst), 1);
    assert!(begin.elapsed() < Duration::from_secs(2));
}

/// An ask that comes while a request runs (the stream came online during
/// the startup fetch) runs as soon as that request ends.
#[tokio::test]
async fn an_ask_during_a_fetch_runs_when_it_ends() {
    let started = Arc::new(AtomicU32::new(0));
    let mut describe = Describe::new(Duration::from_secs(60), Duration::from_secs(60));
    describe.ask_with(request(&started, FIRST));
    describe.ask_with(request(&started, FIRST));
    let step = describe.next().await;
    assert_eq!(step, Step::Ended);
    // The second ask spawned nothing of its own.
    assert_eq!(started.load(Ordering::SeqCst), 1);
    describe.settle_with(step, false, request(&started, FIRST));
    // Not after the 60 s backoff: at once.
    let step = timeout(Duration::from_secs(5), describe.next()).await;
    assert_eq!(step.ok(), Some(Step::Ended));
    assert_eq!(started.load(Ordering::SeqCst), 2);
}

/// Failed requests are retried, each wait doubling up to the cap, and
/// once media is set nothing more is asked.
#[tokio::test]
async fn failed_requests_retry_with_a_capped_backoff_until_known() {
    let started = Arc::new(AtomicU32::new(0));
    let mut describe = Describe::new(FIRST, CAP);
    describe.ask_with(request(&started, Duration::ZERO));
    let mut waits = Vec::new();
    for _ in 0..5 {
        let step = describe.next().await;
        assert_eq!(step, Step::Ended);
        describe.settle_with(step, false, request(&started, Duration::ZERO));
        let ended = Instant::now();
        let step = describe.next().await;
        assert_eq!(step, Step::Due);
        waits.push(ended.elapsed());
        describe.settle_with(step, false, request(&started, Duration::ZERO));
    }
    assert_eq!(started.load(Ordering::SeqCst), 5);
    let floors = [FIRST, FIRST * 2, CAP, CAP, CAP];
    for (wait, floor) in waits.iter().zip(floors) {
        assert!(*wait >= floor, "waited {wait:?}, less than {floor:?}");
        assert!(*wait < floor + Duration::from_secs(1), "waited {wait:?}");
    }
    let step = describe.next().await;
    describe.settle_with(step, true, request(&started, Duration::ZERO));
    assert!(timeout(CAP * 3, describe.next()).await.is_err());
    assert_eq!(started.load(Ordering::SeqCst), 6);
}
