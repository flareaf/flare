//! Confirm only the compared offer while its exact window is live. A
//! durable install retries registration independently of that window
//! (ARCHITECTURE.md D12; docs/guidelines/keys.md K8 and envelopes.md E3).

use std::sync::Arc;

use super::super::{
    install::InstallError,
    window::{self, State},
};
use super::retry_deadline;
use crate::codec::sha256;
use crate::engine::{Core, Loaded};
use crate::net::NetError;
use crate::outcome::{ConfirmLink, Publish};
use crate::store::account::Registration;

impl Core {
    /// `comparison` is the code on the existing device, not a confirmation
    /// of the self-chosen account and device labels in the opened offer.
    pub async fn confirm_link(&self, id: &str, comparison: &str) -> ConfirmLink {
        let Ok(turn) = self.inner.joining.turn.try_lock() else {
            return ConfirmLink::Busy;
        };
        if let Err(outcome) = self.confirm_link_install(id, comparison).await {
            return outcome;
        }
        drop(turn);
        match self.publish().await {
            Publish::Ready { me } => ConfirmLink::Linked { me },
            Publish::Unreachable => ConfirmLink::Unreachable,
            Publish::RateLimited => ConfirmLink::RateLimited,
            Publish::Refused => ConfirmLink::Refused,
            Publish::Busy => ConfirmLink::Busy,
            _ => ConfirmLink::Failed,
        }
    }

    /// Finishes publishing a device whose link was confirmed and installed
    /// but whose registration did not complete (a lost answer, an outage),
    /// without opening a new window; `None` when this account is not such a
    /// device (none, made here with `create_keys`, or already published).
    /// Checked first, so another account's busy or rate-limited publication
    /// is never reported as this resume's, and again inside the publication
    /// turn that would send the request.
    pub async fn resume_link(&self) -> Option<Publish> {
        if !self.link_unpublished().await {
            return None;
        }
        self.publish_turn(true).await
    }

    /// Whether this account is a confirmed link install not yet registered.
    async fn link_unpublished(&self) -> bool {
        let (guard, loaded) = self.session().await;
        matches!(loaded, Loaded::Ready)
            && guard
                .as_ref()
                .and_then(|session| session.account().ok())
                .is_some_and(|account| {
                    matches!(account.registration, Registration::Device)
                        && account.device_id.is_none()
                        && !account.access_lost
                })
    }

    async fn confirm_link_install(&self, id: &str, comparison: &str) -> Result<(), ConfirmLink> {
        {
            let (guard, loaded) = self.session().await;
            match loaded {
                Loaded::Ready
                    if guard.as_ref().is_some_and(|session| {
                        session
                            .account()
                            .is_ok_and(|account| account.link_attempt_id.as_deref() == Some(id))
                    }) =>
                {
                    return Ok(());
                }
                Loaded::Ready => return Err(ConfirmLink::AlreadyRegistered),
                Loaded::Locked => return Err(ConfirmLink::Locked),
                Loaded::Unavailable => return Err(ConfirmLink::Failed),
                Loaded::None => (),
            }
        }
        let (client, window_id) = {
            let mut active = self.inner.joining.active.lock().await;
            let attempt = active
                .as_ref()
                .filter(|attempt| attempt.id == id)
                .ok_or(ConfirmLink::Invalid)?;
            if attempt.expired() {
                *active = None;
                self.inner.joining.rotation.send_replace(());
                return Err(ConfirmLink::Expired);
            }
            let offer = attempt.offered.as_ref().ok_or(ConfirmLink::Invalid)?;
            if offer.comparison != comparison.trim() {
                return Err(ConfirmLink::ComparisonMismatch);
            }
            if attempt
                .poll_after
                .is_some_and(|deadline| deadline > tokio::time::Instant::now())
            {
                return Err(ConfirmLink::RateLimited);
            }
            (Arc::clone(&attempt.bootstrap), attempt.window.clone())
        };
        let observed = window::get(&client, &window_id, false).await;
        let (mut guard, loaded) = self.session().await;
        match loaded {
            Loaded::Ready => return Err(ConfirmLink::AlreadyRegistered),
            Loaded::Locked => return Err(ConfirmLink::Locked),
            Loaded::Unavailable => return Err(ConfirmLink::Failed),
            Loaded::None => (),
        }
        let mut active = self.inner.joining.active.lock().await;
        let attempt = active
            .as_mut()
            .filter(|attempt| attempt.id == id)
            .ok_or(ConfirmLink::Expired)?;
        if attempt.expired()
            || observed
                .as_ref()
                .is_ok_and(|shown| matches!(shown.state, State::Expired))
            || observed
                .as_ref()
                .is_err_and(|error| matches!(error.status(), Some(404 | 410)))
        {
            *active = None;
            self.inner.joining.rotation.send_replace(());
            return Err(ConfirmLink::Expired);
        }
        let observed = match observed {
            Ok(shown) => shown,
            Err(error) if error.status() == Some(429) => {
                attempt.poll_after = Some(retry_deadline(&error));
                return Err(ConfirmLink::RateLimited);
            }
            Err(NetError::Unreachable) => return Err(ConfirmLink::Unreachable),
            Err(_) => return Err(ConfirmLink::Failed),
        };
        let offer = attempt.offered.as_ref().ok_or(ConfirmLink::Invalid)?;
        if observed.expires_at != attempt.expires_at
            || !matches!(&observed.state, State::Offered(sealed) if sha256(sealed) == offer.sealed_digest)
        {
            return Err(ConfirmLink::Invalid);
        }
        let writer = guard.writer().map_err(|_| ConfirmLink::Failed)?;
        let session = self
            .install_link(
                id,
                &attempt.name,
                &attempt.device,
                offer,
                &attempt.roster,
                &writer,
            )
            .await
            .map_err(|failure| match failure {
                InstallError::Locked => ConfirmLink::Locked,
                InstallError::Failed => ConfirmLink::Failed,
            })?;
        *guard = Some(session);
        *active = None;
        self.inner.joining.rotation.send_replace(());
        Ok(())
    }
}
