//! Test-only seams for pin delivery (docs/guidelines/delivery.md D15–D17;
//! compiled only with `test-clock`): a wall clock running ahead of the
//! cell's, and a hold on the next post just before its last check.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::Notify;

use crate::Core;

#[derive(Default)]
pub(crate) struct Seams {
    wall_ahead: AtomicU64,
    post_gate: std::sync::Mutex<Option<(Arc<Notify>, Arc<Notify>)>>,
}

impl Core {
    /// Runs this device's wall clock `millis` ahead of the cell's for pins,
    /// as a device whose clock is fast would be before it hears the cell.
    pub fn set_test_wall_ahead(&self, millis: u64) {
        self.inner
            .pin_seams
            .wall_ahead
            .store(millis, Ordering::Relaxed);
    }

    /// Holds the next application post after it is sealed and before its
    /// last check: `arrived` is notified when it gets there, and it goes on
    /// once `release` is.
    pub fn hold_next_post(&self) -> (Arc<Notify>, Arc<Notify>) {
        let gate = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        if let Ok(mut held) = self.inner.pin_seams.post_gate.lock() {
            *held = Some(gate.clone());
        }
        gate
    }

    /// How many of this device's own pin actions are still being sent:
    /// shown over the accepted state until the cell's answer or their echo.
    pub async fn pending_pin_sends(&self) -> Option<i64> {
        self.with_session(|session| {
            Ok(session
                .store
                .conn()
                .query_row(
                    "SELECT count(*) FROM pin_sends s JOIN outbox o ON o.seq = s.seq",
                    [],
                    |row| row.get(0),
                )
                .map_err(crate::store::StoreError::from)?)
        })
        .await
        .ok()
    }

    pub(crate) fn test_wall_ahead(&self) -> u64 {
        self.inner.pin_seams.wall_ahead.load(Ordering::Relaxed)
    }

    pub(crate) async fn post_gate(&self) {
        let gate = self
            .inner
            .pin_seams
            .post_gate
            .lock()
            .ok()
            .and_then(|mut held| held.take());
        if let Some((arrived, release)) = gate {
            arrived.notify_one();
            release.notified().await;
        }
    }
}
