//! Monotonic delivery retry scheduling (docs/guidelines/delivery.md D16–D18).

use std::time::Duration;
use tokio::time::Instant;

use super::BACKOFF_MAX;
use crate::engine::Core;
use crate::net::NetError;
use crate::session::Failure;

/// A broken send response does not break a healthy receive connection.
/// Retrying waits independently of mailbox traffic and server Retry-After.
pub(super) struct OutboxRetry {
    at: Option<Instant>,
    delay: Duration,
}

impl OutboxRetry {
    pub(super) fn new() -> Self {
        Self {
            at: None,
            delay: Duration::from_secs(1),
        }
    }

    pub(super) fn remaining(&self) -> Option<Duration> {
        self.at
            .map(|at| at.saturating_duration_since(Instant::now()))
    }

    pub(super) async fn flush(&mut self, core: &Core) -> Result<(), Failure> {
        if self.remaining().is_some_and(|delay| !delay.is_zero()) {
            return Ok(());
        }
        match core.flush().await {
            Ok(()) => *self = Self::new(),
            Err(Failure::Net(NetError::Unreachable)) => {
                self.at = Some(Instant::now() + self.delay);
                self.delay = (self.delay * 2).min(BACKOFF_MAX);
            }
            Err(error) => return Err(error),
        }
        Ok(())
    }
}

pub(super) async fn sleep_or_never(due: Option<Duration>) {
    match due {
        Some(due) => tokio::time::sleep(due).await,
        None => std::future::pending().await,
    }
}
