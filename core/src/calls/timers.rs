//! State-bound call timeboxes (app.md F3; wireframe 2.6; decision 31).

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::{Instant, sleep_until};

use super::state::Call;
use crate::clock::RetryClock;
use crate::engine::Core;
use crate::outcome::{CallStateView as State, EndReason};

pub(super) const RING_IN_MS: u64 = 50_000;
const RING_OUT_MS: u64 = 45_000;
const CONNECT_MS: u64 = 30_000;

// Fixture time does not change TURN, maintenance or request signing.
#[cfg(any(test, feature = "test-clock"))]
const FIXTURE_EPOCH: u64 = 1_800_000_000_000;

pub(super) struct Clock {
    unix: RetryClock,
    #[cfg(any(test, feature = "test-clock"))]
    fixture: Option<crate::clock::MaintenanceClock>,
}

impl Default for Clock {
    fn default() -> Self {
        Self {
            unix: RetryClock::new(),
            #[cfg(any(test, feature = "test-clock"))]
            fixture: None,
        }
    }
}
impl Clock {
    pub(super) fn now(&self) -> u64 {
        #[cfg(any(test, feature = "test-clock"))]
        if let Some(fixture) = &self.fixture {
            return FIXTURE_EPOCH.saturating_add(fixture.now().saturating_mul(1000));
        }
        self.unix.millis()
    }
}

impl Core {
    pub(crate) fn call_now(&self) -> u64 {
        self.inner.calls.1.now()
    }

    #[cfg(any(test, feature = "test-clock"))]
    pub fn with_test_call_clock(mut self, clock: crate::TestClock) -> Option<Self> {
        Arc::get_mut(&mut self.inner)?.calls.1.fixture =
            Some(crate::clock::MaintenanceClock::with_test(clock));
        Some(self)
    }

    #[cfg(any(test, feature = "test-clock"))]
    pub(crate) fn inherit_call_clock(&self, other: &mut Core) {
        if let Some(inner) = Arc::get_mut(&mut other.inner) {
            inner
                .calls
                .1
                .fixture
                .clone_from(&self.inner.calls.1.fixture);
        }
    }

    pub(super) fn arm_call(&self, id: &str, call: &mut Call, now: u64) {
        let (until, reason, notify_peer) = match call.state {
            State::RingingOut => (now.saturating_add(RING_OUT_MS), EndReason::Missed, true),
            State::RingingIn => (call.deadline, EndReason::Missed, false),
            State::Connecting => (now.saturating_add(CONNECT_MS), EndReason::Failed, true),
            State::Active | State::Ended => return,
        };
        let (keep, mut canceled) = watch::channel(());
        call.timebox = Some(keep);
        call.deadline = until;
        let at = Instant::now() + Duration::from_millis(until.saturating_sub(now));
        #[cfg(any(test, feature = "test-clock"))]
        let clock = self.inner.calls.1.fixture.clone();
        let core = Arc::downgrade(&self.inner);
        let net = call.net.clone();
        let id = id.to_owned();
        let state = call.state;
        tokio::spawn(async move {
            let wait = async {
                #[cfg(any(test, feature = "test-clock"))]
                if let Some(clock) = clock {
                    clock
                        .wait_until(until.saturating_sub(FIXTURE_EPOCH).div_ceil(1000))
                        .await;
                    return;
                }
                sleep_until(at).await;
            };
            tokio::select! {
                biased;
                _ = canceled.changed() => return,
                () = wait => {},
            }
            if let (Some(inner), Some(net)) = (core.upgrade(), net.upgrade()) {
                Core { inner }
                    .finish_call(&id, reason, Some((state, &net)), notify_peer)
                    .await;
            }
        });
    }
}
