//! Local maintenance time for device upkeep (ARCHITECTURE.md §8), separate
//! from request signing and cell clock correction (docs/guidelines/keys.md K1).

use std::time::Duration;

#[cfg(any(test, feature = "test-clock"))]
use tokio::sync::watch;

use super::unix_seconds;

#[derive(Clone, Default)]
pub(crate) struct MaintenanceClock {
    #[cfg(any(test, feature = "test-clock"))]
    test: Option<TestClock>,
}

impl MaintenanceClock {
    #[cfg(any(test, feature = "test-clock"))]
    pub(crate) fn with_test(test: TestClock) -> Self {
        Self { test: Some(test) }
    }

    pub(crate) fn now(&self) -> u64 {
        #[cfg(any(test, feature = "test-clock"))]
        if let Some(test) = &self.test {
            return test.elapsed.borrow().as_secs();
        }
        unix_seconds()
    }

    /// Wait for the deadline in this clock's seconds. Capture the deadline
    /// before running upkeep so an advance during upkeep is not lost. The
    /// future can be dropped and recreated with the same deadline on wake.
    pub(crate) async fn wait_until(&self, deadline: u64) {
        #[cfg(any(test, feature = "test-clock"))]
        if let Some(test) = &self.test {
            let mut receiver = test.elapsed.subscribe();
            // Checks the current value even if the advance predated subscription.
            // The sender lives for this entire wait.
            let _ = receiver
                .wait_for(|elapsed| elapsed.as_secs() >= deadline)
                .await;
            return;
        }

        let remaining = deadline.saturating_sub(self.now());
        if remaining != 0 {
            tokio::time::sleep(Duration::from_secs(remaining)).await;
        }
    }
}

/// Manually advanced time for a single test fixture. Clone it into every
/// participating install, including when reopening one. It starts at zero
/// and never advances signing time or Tokio's timer.
#[cfg(any(test, feature = "test-clock"))]
#[derive(Clone)]
pub struct TestClock {
    elapsed: watch::Sender<Duration>,
}

#[cfg(any(test, feature = "test-clock"))]
impl TestClock {
    pub fn new() -> Self {
        let (elapsed, _) = watch::channel(Duration::ZERO);
        Self { elapsed }
    }

    pub fn advance(&self, by: Duration) {
        self.elapsed.send_if_modified(|elapsed| {
            let next = elapsed.saturating_add(by);
            if next == *elapsed {
                return false;
            }
            *elapsed = next;
            true
        });
    }
}

#[cfg(any(test, feature = "test-clock"))]
impl Default for TestClock {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn an_advance_before_polling_survives_reopen_and_cancellation() {
        let test = TestClock::new();
        let first = MaintenanceClock::with_test(test.clone());
        assert_eq!(first.now(), 0);
        let deadline = first.now() + 60;
        assert!(
            tokio::time::timeout(Duration::ZERO, first.wait_until(deadline))
                .await
                .is_err()
        );
        drop(first);

        let timer = tokio::time::Instant::now();
        test.advance(Duration::from_secs(60));
        let reopened = MaintenanceClock::with_test(test);
        assert_eq!(reopened.now(), deadline);
        assert!(
            tokio::time::timeout(Duration::ZERO, reopened.wait_until(deadline))
                .await
                .is_ok()
        );
        assert_eq!(tokio::time::Instant::now(), timer);
    }

    #[tokio::test(start_paused = true)]
    async fn reaching_the_deadline_wakes_all_waiters_in_only_that_fixture() {
        let test = TestClock::new();
        let phone = MaintenanceClock::with_test(test.clone());
        let laptop = MaintenanceClock::with_test(test.clone());
        let unrelated = MaintenanceClock::with_test(TestClock::new());

        let (phone, laptop, ()) = tokio::join!(
            biased;
            tokio::time::timeout(Duration::from_secs(1), phone.wait_until(60)),
            tokio::time::timeout(Duration::from_secs(1), laptop.wait_until(60)),
            async {
                test.advance(Duration::from_millis(59_500));
                assert_eq!(phone.now(), 59);
                assert!(
                    tokio::time::timeout(Duration::ZERO, phone.wait_until(60))
                        .await
                        .is_err()
                );
                test.advance(Duration::from_millis(500));
                assert!(
                    tokio::time::timeout(Duration::ZERO, unrelated.wait_until(60))
                        .await
                        .is_err()
                );
            },
        );
        assert!(phone.is_ok());
        assert!(laptop.is_ok());
    }
}
