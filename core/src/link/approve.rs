//! Approve a specific joining key, resend only the exact saved offer, and
//! announce only authenticated membership (D12; envelopes.md E2–E5, keys.md K8).

use std::sync::Arc;
use tokio::sync::{Mutex, Notify};

use super::code::{LinkCode, WindowId};
use super::discovery::Roster;
use super::offer::{self, Offer, Seed};
use super::window::{self, State};
use crate::codec::{new_id, sha256};
use crate::engine::Core;
use crate::net::NetError;
use crate::outcome::{LinkInspection, OfferLink};
use crate::session::{Failure, Net, Session};
use crate::store::{link, own};

#[derive(Default)]
pub(crate) struct Approving {
    pub(super) turn: Mutex<()>,
    pub wake: Notify,
}

pub(super) struct Scope {
    pub net: Arc<Net>,
    pub identity: [u8; 32],
}

impl Core {
    pub(super) async fn approval_scope(&self) -> Result<Scope, Failure> {
        self.with_session(|session| {
            if !session.net.registered() {
                return Err(Failure::State);
            }
            Ok(Scope {
                net: Arc::clone(&session.net),
                identity: session.identity,
            })
        })
        .await
    }

    pub async fn inspect_link(&self, text: &str) -> LinkInspection {
        let Some(code) = LinkCode::parse(text) else {
            return LinkInspection::Invalid;
        };
        let result = async {
            let scope = self.approval_scope().await?;
            if !in_server(&scope.net, &code).await? {
                return Ok(LinkInspection::ForeignServer);
            }
            let answer = window::get(&scope.net.client, &code.window_id, false).await?;
            Ok(match answer.state {
                State::Waiting => LinkInspection::Device {
                    name: code.name,
                    os: code.os,
                    asked_seconds: window::LIFETIME_SECS.saturating_sub(
                        answer
                            .expires_at
                            .saturating_sub(scope.net.client.cell_now()),
                    ),
                },
                State::Expired => LinkInspection::Expired,
                State::Offered(_) => LinkInspection::Taken,
            })
        }
        .await;
        match result {
            Ok(result) => result,
            Err(Failure::Net(NetError::Unreachable)) => LinkInspection::Unreachable,
            Err(Failure::Net(error)) if matches!(error.status(), Some(404 | 410)) => {
                LinkInspection::Expired
            }
            Err(Failure::Net(error)) if error.status() == Some(429) => LinkInspection::RateLimited,
            Err(_) => LinkInspection::Failed,
        }
    }

    /// Approve the exact code inspected by this device. The new label comes
    /// from that code; the approving label comes from this local account.
    pub async fn offer_link(&self, text: &str) -> OfferLink {
        let Some(code) = LinkCode::parse(text) else {
            return OfferLink::Invalid;
        };
        let Ok(_turn) = self.inner.approving.turn.try_lock() else {
            return OfferLink::Busy;
        };
        match self.try_offer(code).await {
            Ok(result) => result,
            Err(Failure::Net(NetError::Unreachable)) => OfferLink::Unreachable,
            Err(Failure::Net(error)) if matches!(error.status(), Some(404 | 410)) => {
                OfferLink::Expired
            }
            Err(Failure::Net(error)) if error.status() == Some(429) => OfferLink::RateLimited,
            Err(_) => OfferLink::Failed,
        }
    }

    async fn try_offer(&self, code: LinkCode) -> Result<OfferLink, Failure> {
        let scope = self.approval_scope().await?;
        if !in_server(&scope.net, &code).await? {
            return Ok(OfferLink::ForeignServer);
        }
        let shown = window::get(&scope.net.client, &code.window_id, false).await?;
        let stored = self
            .with_session(|s| {
                scope.check(s)?;
                Ok(link::get(s.store.conn(), code.window_id.as_str())?)
            })
            .await?;
        let approved = if let Some(stored) = stored {
            if stored.subject != code.device_key {
                return Ok(OfferLink::AlreadyOffered);
            }
            stored
        } else {
            match &shown.state {
                State::Expired => return Ok(OfferLink::Expired),
                State::Offered(_) => return Ok(OfferLink::AlreadyOffered),
                State::Waiting => (),
            }
            if !self.reach_ready_for_link().await {
                return Ok(OfferLink::ReachNotReady);
            }
            self.ensure_own_group().await?;
            if !crate::own::admission_ready(self).await? {
                return Ok(OfferLink::ReachNotReady);
            }
            let vault = self
                .read_vault()
                .await
                .map_err(|_| Failure::State)?
                .ok_or(Failure::State)?;
            if vault.identity.verifying_key().to_bytes() != scope.identity
                || vault.device.verifying_key().to_bytes() != scope.net.subject_key()
            {
                return Err(Failure::State);
            }
            self.with_session(|s| {
                scope.check(s)?;
                let account = s.account()?;
                let approver = account.device_name.unwrap_or_else(|| account.name.clone());
                let offer = Offer {
                    identity_seed: Seed::new(vault.identity.as_bytes()),
                    recovery_key: None,
                    server: code.server.clone(),
                    cell_host: account.cell_host,
                    own_group_id: own::delivery_id(s.store.conn())?.ok_or(Failure::State)?,
                    account_name: account.name,
                    approver: approver.clone(),
                    approver_device_id: account.device_id.ok_or(Failure::State)?,
                };
                let sealed = offer::seal(&offer, &code.device_key, &code.window_id)
                    .ok_or(Failure::Policy)?;
                let approved = link::Approval {
                    window_id: code.window_id.as_str().to_owned(),
                    subject: code.device_key,
                    offer_digest: sha256(&sealed),
                    device_name: code.name,
                    approved_on: approver,
                    sealed,
                    expires_at: shown.expires_at,
                    notice_id: new_id(),
                    offered: false,
                    received: false,
                };
                s.save(|tx| link::prepare(tx, &approved))?;
                Ok(approved)
            })
            .await?
        };
        self.inner.approving.wake.notify_one();
        self.finish_offer(&scope, &code.window_id, &approved, shown.state)
            .await
    }

    pub(super) async fn finish_offer(
        &self,
        scope: &Scope,
        id: &WindowId,
        approval: &link::Approval,
        state: State,
    ) -> Result<OfferLink, Failure> {
        let state = match state {
            State::Waiting if approval.sealed.is_empty() => return Ok(OfferLink::AlreadyOffered),
            State::Waiting => match window::offer(&scope.net, id, &approval.sealed).await {
                Ok(()) => {
                    self.mark_offered(scope, id).await?;
                    return Ok(approved_result(scope, id, approval));
                }
                Err(Failure::Net(error))
                    if error.status() == Some(409) || matches!(error, NetError::Unreachable) =>
                {
                    match window::get(&scope.net.client, id, false).await {
                        Ok(window) => window.state,
                        Err(_) => return Err(error.into()),
                    }
                }
                Err(error) => return Err(error),
            },
            other => other,
        };
        match state {
            State::Offered(sealed) if sha256(&sealed) == approval.offer_digest => {
                self.mark_offered(scope, id).await?;
                Ok(approved_result(scope, id, approval))
            }
            State::Offered(_) => {
                self.with_session(|s| {
                    scope.check(s)?;
                    s.save(|tx| link::discard(tx, id.as_str()))
                })
                .await?;
                Ok(OfferLink::AlreadyOffered)
            }
            State::Expired => {
                self.expire_offer(scope, id).await?;
                Ok(OfferLink::Expired)
            }
            State::Waiting => Ok(OfferLink::Unreachable),
        }
    }

    pub(super) async fn expire_offer(
        &self,
        scope: &Scope,
        window: &WindowId,
    ) -> Result<(), Failure> {
        self.with_session(|s| {
            scope.check(s)?;
            s.save(|tx| link::window_ended(tx, window.as_str()))
        })
        .await
    }

    async fn mark_offered(&self, scope: &Scope, window: &WindowId) -> Result<(), Failure> {
        self.with_session(|s| {
            scope.check(s)?;
            s.save(|tx| link::offered(tx, window.as_str()))
        })
        .await
    }
}

fn approved_result(scope: &Scope, id: &WindowId, approval: &link::Approval) -> OfferLink {
    OfferLink::Offered {
        comparison: offer::comparison(&scope.identity, &approval.subject, id),
    }
}

async fn in_server(net: &Net, code: &LinkCode) -> Result<bool, Failure> {
    let roster = Roster::read(&net.client).await?;
    Ok(roster.server == code.server && roster.contains(code.window_id.host()))
}

impl Scope {
    pub(super) fn check(&self, session: &Session) -> Result<(), Failure> {
        if Arc::ptr_eq(&self.net, &session.net) {
            Ok(())
        } else {
            Err(Failure::State)
        }
    }
}
