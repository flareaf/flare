//! Own-device admission and key package replenishment (delivery.md D2,
//! keys.md K12). Neither waits with the mailbox or outbox turn held.

use std::time::Duration;

use super::{BACKOFF_MAX, upkeep_delay};
use crate::engine::{AdmissionStep, Core};
use crate::outcome::GroupChange;

impl Core {
    pub(super) async fn run_own_bootstrap(&self) {
        let mut backoff = Duration::from_secs(1);
        loop {
            if !self.registered().await {
                self.inner.own_wake.notified().await;
                continue;
            }
            let result = async {
                self.ensure_own_group().await?;
                if crate::own::admission_ready(self).await? {
                    self.try_add_own_devices().await
                } else {
                    Ok(AdmissionStep::Report(GroupChange::Done))
                }
            }
            .await;
            let wake = self.inner.own_wake.notified();
            match result {
                Ok(AdmissionStep::Report(GroupChange::Pending)) => {
                    tokio::select! {
                        () = wake => (),
                        () = tokio::time::sleep(backoff) => (),
                    }
                    backoff = (backoff * 2).min(BACKOFF_MAX);
                }
                // A wake cannot lift the cell's delay.
                Ok(AdmissionStep::Deferred { wait, .. }) => tokio::time::sleep(wait).await,
                Ok(AdmissionStep::Report(_)) => {
                    backoff = Duration::from_secs(1);
                    wake.await;
                }
                Err(error) => tokio::time::sleep(upkeep_delay(&error)).await,
            }
        }
    }

    /// Welcomes consume one-time packages. Replenish during a healthy
    /// followed stream; waiting for a reconnect strands large admissions.
    pub(super) async fn run_key_refill(&self) {
        loop {
            self.inner.keys_wake.notified().await;
            while self.registered().await {
                match self.refill().await {
                    Ok(()) => break,
                    Err(error) => tokio::time::sleep(upkeep_delay(&error)).await,
                }
            }
        }
    }
}
