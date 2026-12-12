//! A joining device keeps its offer in memory until explicit confirmation.
//! Only then does it install the durable registration intent (D5, D12;
//! docs/guidelines/envelopes.md E2–E5 and keys.md K8).

mod confirm;

use std::sync::Arc;
use std::time::Duration;

use ed25519_dalek::SigningKey;
use tokio::sync::{Mutex, watch};
use tokio::time::Instant;

use super::code::{LinkCode, WindowId};
use super::discovery::Roster;
use super::offer::{self, Offer};
use super::window::{self, State};
use crate::codec::{new_id, random, sha256};
use crate::engine::{Core, Loaded};
use crate::net::{CellAddr, Client, NetError};
use crate::outcome::{CancelLink, DeviceOs, LinkOffer, OpenLink};
use crate::text::clean_name;

pub(crate) struct Joining {
    active: Mutex<Option<Attempt>>,
    turn: Mutex<Option<Instant>>,
    poll: Mutex<()>,
    rotation: watch::Sender<()>,
}

impl Default for Joining {
    fn default() -> Self {
        let (rotation, _) = watch::channel(());
        Self {
            active: Mutex::new(None),
            turn: Mutex::new(None),
            poll: Mutex::new(()),
            rotation,
        }
    }
}

impl Joining {
    pub(crate) async fn exclusive(&self) -> tokio::sync::MutexGuard<'_, Option<Instant>> {
        self.turn.lock().await
    }

    pub(crate) async fn discard(&self) {
        *self.active.lock().await = None;
        self.rotation.send_replace(());
    }
}

struct Attempt {
    id: String,
    name: String,
    window: WindowId,
    expires_at: u64,
    deadline: Instant,
    device: SigningKey,
    bootstrap: Arc<Client>,
    roster: Roster,
    offered: Option<Opened>,
    poll_after: Option<Instant>,
}

pub(super) struct Opened {
    pub(super) details: Offer,
    pub(super) home: CellAddr,
    pub(super) sealed_digest: [u8; 32],
    comparison: String,
}

impl Attempt {
    fn state(&self) -> LinkOffer {
        if let Some(offer) = &self.offered {
            LinkOffer::Offered {
                attempt_id: self.id.clone(),
                account_name: offer.details.account_name.clone(),
                server: self.roster.server.clone(),
                approved_on: offer.details.approver.clone(),
                comparison: offer.comparison.clone(),
            }
        } else {
            LinkOffer::Waiting {
                attempt_id: self.id.clone(),
                expires_at: self.expires_at,
            }
        }
    }

    fn expired(&self) -> bool {
        self.deadline <= Instant::now()
    }
}

impl Core {
    pub async fn open_link_window(&self, name: &str) -> OpenLink {
        let Some(name) = clean_name(name) else {
            return OpenLink::InvalidName;
        };
        let Ok(mut open_after) = self.inner.joining.turn.try_lock() else {
            return OpenLink::Busy;
        };
        if open_after.is_some_and(|deadline| deadline > Instant::now()) {
            return OpenLink::RateLimited;
        }
        let (_, loaded) = self.session().await;
        match loaded {
            Loaded::None => (),
            Loaded::Locked => return OpenLink::Locked,
            Loaded::Ready => return OpenLink::AlreadyRegistered,
            Loaded::Unavailable => return OpenLink::Failed,
        }
        let opened = async {
            let bootstrap = Arc::new(Client::new(self.inner.settings.cell.clone())?);
            let roster = Roster::read(&bootstrap).await?;
            let opened = window::open(&bootstrap).await?;
            if !roster.contains(opened.window_id.host()) || !matches!(opened.state, State::Waiting)
            {
                return Err(NetError::Unexpected);
            }
            let seconds = opened
                .expires_at
                .saturating_sub(bootstrap.cell_now())
                .min(window::LIFETIME_SECS);
            if seconds == 0 {
                return Err(NetError::Unexpected);
            }
            let device = SigningKey::from_bytes(&random());
            let code = LinkCode {
                server: roster.server.clone(),
                window_id: opened.window_id.clone(),
                device_key: device.verifying_key().to_bytes(),
                name: name.clone(),
                os: DeviceOs::this(),
            };
            let link = code.encode().ok_or(NetError::Unexpected)?;
            let qr = crate::invites::qr(&link).ok_or(NetError::Unexpected)?;
            let id = new_id();
            let answer = OpenLink::Open {
                attempt_id: id.clone(),
                link,
                qr,
                expires_at: opened.expires_at,
            };
            Ok((
                answer,
                Attempt {
                    id,
                    name,
                    window: opened.window_id,
                    expires_at: opened.expires_at,
                    deadline: Instant::now() + Duration::from_secs(seconds),
                    device,
                    bootstrap,
                    roster,
                    offered: None,
                    poll_after: None,
                },
            ))
        }
        .await;
        match opened {
            Ok((result, attempt)) => {
                let mut active = self.inner.joining.active.lock().await;
                *active = Some(attempt);
                self.inner.joining.rotation.send_replace(());
                result
            }
            Err(NetError::Unreachable) => OpenLink::Unreachable,
            Err(error) if error.status() == Some(429) => {
                *open_after = Some(retry_deadline(&error));
                OpenLink::RateLimited
            }
            Err(_) => OpenLink::Failed,
        }
    }

    pub async fn link_state(&self) -> LinkOffer {
        let mut active = self.inner.joining.active.lock().await;
        let Some(attempt) = active.as_ref() else {
            return LinkOffer::Idle;
        };
        if attempt.expired() {
            *active = None;
            self.inner.joining.rotation.send_replace(());
            return LinkOffer::Expired;
        }
        attempt.state()
    }

    /// Sleeps for this attempt only, honoring a cell's Retry-After and expiry.
    /// `None` waits for expiry without sending any more requests.
    pub async fn wait_link_retry(&self, id: &str, delay: Option<Duration>) {
        let (until, mut rotation) = {
            let active = self.inner.joining.active.lock().await;
            let Some(attempt) = active.as_ref().filter(|attempt| attempt.id == id) else {
                return;
            };
            let until = delay.map_or(attempt.deadline, |delay| {
                let now = Instant::now();
                (now + delay)
                    .max(attempt.poll_after.unwrap_or(now))
                    .min(attempt.deadline)
            });
            (until, self.inner.joining.rotation.subscribe())
        };
        tokio::select! {
            () = tokio::time::sleep_until(until) => {},
            _ = rotation.changed() => {},
        }
    }

    /// At most one poll; opening or canceling an attempt interrupts it.
    pub async fn wait_link_offer(&self, id: &str) -> LinkOffer {
        let Ok(_poll) = self.inner.joining.poll.try_lock() else {
            return LinkOffer::Busy;
        };
        let (bootstrap, window_id, deadline, mut rotation) = {
            let active = self.inner.joining.active.lock().await;
            let Some(attempt) = active.as_ref().filter(|attempt| attempt.id == id) else {
                return LinkOffer::Idle;
            };
            if attempt.offered.is_some() && !attempt.expired() {
                return attempt.state();
            }
            if attempt
                .poll_after
                .is_some_and(|deadline| deadline > Instant::now())
            {
                return LinkOffer::RateLimited;
            }
            (
                Arc::clone(&attempt.bootstrap),
                attempt.window.clone(),
                attempt.deadline,
                self.inner.joining.rotation.subscribe(),
            )
        };
        let answer = tokio::select! {
            answer = window::get(&bootstrap, &window_id, true) => Some(answer),
            _ = rotation.changed() => return LinkOffer::Idle,
            () = tokio::time::sleep_until(deadline) => None,
        };
        let mut held = self.inner.joining.active.lock().await;
        let Some(attempt) = held.as_mut().filter(|attempt| attempt.id == id) else {
            return LinkOffer::Idle;
        };
        if attempt.expired()
            || answer.as_ref().is_none_or(|answer| {
                answer
                    .as_ref()
                    .is_err_and(|error| matches!(error.status(), Some(404 | 410)))
            })
        {
            *held = None;
            self.inner.joining.rotation.send_replace(());
            return LinkOffer::Expired;
        }
        let answer = match answer {
            Some(Ok(answer)) => answer,
            Some(Err(NetError::Unreachable)) => return LinkOffer::Unreachable,
            Some(Err(error)) if error.status() == Some(429) => {
                attempt.poll_after = Some(retry_deadline(&error));
                return LinkOffer::RateLimited;
            }
            _ => return LinkOffer::Failed,
        };
        match answer.state {
            State::Expired => {
                *held = None;
                self.inner.joining.rotation.send_replace(());
                LinkOffer::Expired
            }
            _ if answer.expires_at != attempt.expires_at => LinkOffer::Failed,
            State::Waiting => attempt.state(),
            State::Offered(sealed) => {
                let Some(offer) = offer::open(&sealed, &attempt.device, &attempt.window) else {
                    return LinkOffer::Failed;
                };
                let Some(home) = attempt.roster.home(self, &offer) else {
                    return LinkOffer::ForeignServer;
                };
                let identity =
                    SigningKey::from_bytes(offer.identity_seed.as_bytes()).verifying_key();
                let comparison = offer::comparison(
                    identity.as_bytes(),
                    attempt.device.verifying_key().as_bytes(),
                    &attempt.window,
                );
                attempt.offered = Some(Opened {
                    details: offer,
                    home,
                    sealed_digest: sha256(&sealed),
                    comparison,
                });
                attempt.state()
            }
        }
    }
    pub async fn cancel_link(&self, id: &str) -> CancelLink {
        let _turn = self.inner.joining.turn.lock().await;
        let mut active = self.inner.joining.active.lock().await;
        if active.as_ref().is_some_and(|attempt| attempt.id == id) {
            *active = None;
            self.inner.joining.rotation.send_replace(());
            return CancelLink::Done;
        }
        drop(active);
        if self
            .with_session(|s| Ok(s.account()?.link_attempt_id.as_deref() == Some(id)))
            .await
            .unwrap_or(false)
        {
            CancelLink::AlreadyConfirmed
        } else {
            CancelLink::NotFound
        }
    }
}

fn retry_deadline(error: &NetError) -> Instant {
    Instant::now() + Duration::from_secs(error.retry_after().unwrap_or(2).clamp(1, 86_400))
}
