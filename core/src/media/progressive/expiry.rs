//! A lease no read uses for two minutes ends by itself (docs/guidelines/
//! app.md F8; delivery.md D13): a timer kept for that exact lease revokes
//! it at its deadline and lowers the demand its Play held, without waiting
//! for another request. A read in the meantime moves the deadline; an End
//! or a replacement stops the timer at once.

use tokio::sync::watch;
use tokio::time::Instant;

use super::{FileKey, IDLE, Leases};
use crate::engine::Core;

enum Expiry {
    /// The lease is no longer live: ended, replaced or expired already.
    Gone,
    /// A read used it since: wait for the new deadline.
    Later(Instant),
    /// Revoked now, with the demand its attempt gave back.
    Expired(Option<FileKey>),
}

impl Leases {
    fn expiry(&self, id: &[u8; 32]) -> Expiry {
        let Ok(mut state) = self.state.lock() else {
            return Expiry::Gone;
        };
        let Some(lease) = state.lease.as_ref().filter(|lease| lease.id == *id) else {
            return Expiry::Gone;
        };
        let deadline = lease.used + IDLE;
        if Instant::now() < deadline {
            return Expiry::Later(deadline);
        }
        Expiry::Expired(state.take_lease())
    }

    /// Wait out lease `id`'s idle deadline, however often a read moves it:
    /// the demand to lower once it expires, or nothing once it is gone.
    pub(super) async fn idle_out(
        &self,
        id: [u8; 32],
        mut revoked: watch::Receiver<bool>,
    ) -> Option<FileKey> {
        loop {
            let deadline = match self.expiry(&id) {
                Expiry::Gone => return None,
                Expiry::Later(deadline) => deadline,
                Expiry::Expired(demand) => return demand,
            };
            tokio::select! {
                () = tokio::time::sleep_until(deadline) => (),
                _ = async { revoked.wait_for(|revoked| *revoked).await.is_ok() } => return None,
            }
        }
    }
}

impl Core {
    /// Keep lease `id`'s idle timer for as long as the lease lives.
    pub(super) fn expire_idle(&self, id: [u8; 32], revoked: watch::Receiver<bool>) {
        let core = self.clone();
        tokio::spawn(async move {
            let demand = core.inner.playback.idle_out(id, revoked).await;
            core.lower_demand(demand).await;
        });
    }
}

#[cfg(test)]
#[path = "expiry_tests.rs"]
mod tests;
