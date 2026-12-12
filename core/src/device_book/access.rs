//! Pause network work only after revalidating the current device at its
//! recorded home. Transport loss does not change MLS membership or erase
//! the local store (ARCHITECTURE.md D5, D14; app.md F3; keys.md K1).

use std::sync::Arc;
use std::time::Duration;

use reqwest::Method;
use tokio::time::Instant;

use crate::engine::Core;
use crate::link::Roster;
use crate::net::{Client, Signer};
use crate::notify::CallNotice;
use crate::outcome::Event;
use crate::session::{Failure, Net};
use crate::store::account;

impl Core {
    /// The followed mailbox already retried correctable nonce or clock
    /// skew. A second, independent signed request has fresh cell discovery
    /// and a fresh challenge. A wrong cell or unavailable network cannot
    /// declare loss of access to this account.
    pub(crate) async fn verify_mailbox_refusal(&self, net: &Net, refusal: &Failure) {
        if matches!(refusal, Failure::Net(error) if error.status() == Some(401)) {
            let _ = self.revalidate_device_access(false, Some(net)).await;
        }
    }

    /// Explicit Retry is the only network action while access is paused.
    pub async fn retry_device_access(&self) -> crate::outcome::AccountState {
        let current = self.account().await;
        if !matches!(
            current,
            crate::outcome::AccountState::DeviceAccessLost { .. }
        ) {
            return current;
        }
        let _ = self.revalidate_device_access(true, None).await;
        self.account().await
    }

    async fn revalidate_device_access(
        &self,
        retry: bool,
        expected: Option<&Net>,
    ) -> Result<(), Failure> {
        let Ok(mut after) = self.inner.access_probe.try_lock() else {
            return Ok(());
        };
        if after.is_some_and(|deadline| deadline > Instant::now()) {
            return Ok(());
        }
        let (net, server, identity) = self
            .with_session(|session| {
                if session.agent.is_some()
                    || session.net.access_lost() != retry
                    || expected.is_some_and(|net| !std::ptr::eq(net, session.net.as_ref()))
                    || session.net.device_id().is_none()
                {
                    return Err(Failure::State);
                }
                let account = session.account()?;
                let server = account.server.ok_or(Failure::State)?;
                Ok((Arc::clone(&session.net), server, session.identity))
            })
            .await?;
        let probe = fresh_probe(&net, &server, &identity).await;
        let lost = match probe {
            Ok(()) => false,
            Err(Failure::Net(error)) if error.signature_refused() => true,
            Err(error) => {
                let wait = crate::sync::upkeep_delay(&error)
                    .clamp(Duration::from_secs(1), Duration::from_secs(86_400));
                *after = Some(Instant::now() + wait);
                return Err(error);
            }
        };
        if lost {
            *after = Some(Instant::now() + Duration::from_secs(2));
        }
        let changed = self
            .with_session(|session| {
                if !Arc::ptr_eq(&net, &session.net) {
                    return Err(Failure::State);
                }
                if session.net.access_lost() == lost {
                    return Ok(false);
                }
                let now = lost.then(crate::clock::unix_seconds);
                let notices = session.save(|tx| {
                    account::set_access_lost(tx, now)?;
                    if lost {
                        CallNotice::clear_pending(tx)
                    } else {
                        Ok(Vec::new())
                    }
                })?;
                session.net.set_access_lost(lost);
                #[cfg(feature = "private-link-previews")]
                if lost {
                    self.inner.previews.clear();
                }
                let notices = self.project_call_notices(session, notices);
                self.queue_call_notifications(session, notices);
                Ok(true)
            })
            .await?;
        if changed {
            self.deliver_call_notifications();
            if lost && let Some(event) = self.invalidate_call() {
                self.emit(event);
            }
            self.emit(Event::DevicesChanged);
            if !lost {
                self.inner.wake.notify_one();
                self.inner.reach_wake.notify_one();
                self.inner.own_wake.notify_one();
                self.inner.legacy_wake.notify_one();
                self.inner.keys_wake.notify_one();
                self.inner.approving.wake.notify_one();
                self.inner.maintenance_wake.notify_one();
                self.inner.history_wake.notify_one();
            }
        }
        Ok(())
    }
}

async fn fresh_probe(net: &Net, server: &str, identity: &[u8; 32]) -> Result<(), Failure> {
    let client = Client::new(net.client.cell().clone())?;
    let roster = Roster::read(&client).await.map_err(|error| {
        // Public discovery can be blocked by an intermediary. It is never
        // proof a correctly authenticated device was refused.
        if error.status() == Some(401) {
            Failure::State
        } else {
            error.into()
        }
    })?;
    if roster.server != server {
        return Err(Failure::State);
    }
    let id = net.device_id().ok_or(Failure::State)?;
    let signer = Signer {
        key: net.registration_signer().key,
        keyid: &id,
    };
    // A failed unsigned challenge cannot be mistaken for a signed refusal.
    // The probe uses the already obtained, uncached nonce.
    let reply = client
        .signed_fresh(&signer, Method::GET, "/v1/devices")
        .await?;
    super::list::verify_reply(net, identity, &reply)?;
    Ok(())
}

#[cfg(test)]
#[path = "access_tests.rs"]
mod tests;
