//! Reconcile locally approved joins after restart and journal one notice
//! after the exact enrolled device is admitted (D12; envelopes.md E2/E4).

use std::time::Duration;

use super::{approve::Scope, code::WindowId, window};
use crate::clock::unix_millis;
use crate::content::{AccountNotice, Body, Envelope};
use crate::credential::Kind;
use crate::device_book::registered_devices;
use crate::engine::Core;
use crate::outcome::Event;
use crate::session::Failure;
use crate::store::{link, own};

const PAGE: usize = 8;

impl Core {
    pub(crate) async fn run_link_approvals(&self) {
        let mut cursor = String::new();
        let mut retry = Duration::from_secs(1);
        loop {
            match self.approval_step(&mut cursor).await {
                Ok(false) | Err(Failure::State) => {
                    retry = Duration::from_secs(1);
                    self.inner.approving.wake.notified().await;
                }
                Ok(true) => {
                    tokio::select! {
                        () = self.inner.approving.wake.notified() => retry = Duration::from_secs(1),
                        () = tokio::time::sleep(retry) => retry = (retry * 2).min(Duration::from_secs(30)),
                    }
                }
                Err(error) => tokio::time::sleep(crate::sync::upkeep_delay(&error)).await,
            }
        }
    }

    async fn approval_step(&self, cursor: &mut String) -> Result<bool, Failure> {
        let Ok(_turn) = self.inner.approving.turn.try_lock() else {
            return Ok(true);
        };
        let scope = self.approval_scope().await?;
        let approvals = self
            .with_session(|s| {
                scope.check(s)?;
                Ok(link::pending(s.store.conn(), cursor, PAGE)?)
            })
            .await?;
        if approvals.is_empty() {
            return Ok(!std::mem::take(cursor).is_empty());
        }
        let devices = registered_devices(&scope.net, &scope.identity).await?;
        for pending in &approvals {
            // Advance before touching a forwarded window. A failed peer
            // may wait a sweep; it cannot pin the page ahead of other offers.
            cursor.clone_from(&pending.window_id);
            if let Some(device) = devices
                .iter()
                .find(|device| device.subject_key == pending.subject)
            {
                self.inner.own_wake.notify_one();
                if pending.received {
                    self.notice_if_joined(&scope, pending, &device.device_id)
                        .await?;
                }
            }
            if !pending.offered && !pending.sealed.is_empty() {
                let id = WindowId::parse(&pending.window_id).ok_or(Failure::State)?;
                let window = window::get(&scope.net.client, &id, false).await;
                let result = match window {
                    Ok(shown) => self
                        .finish_offer(&scope, &id, pending, shown.state)
                        .await
                        .map(|_| ()),
                    Err(error) if matches!(error.status(), Some(404 | 410)) => {
                        self.expire_offer(&scope, &id).await
                    }
                    Err(error) => Err(error.into()),
                };
                match result {
                    Ok(()) | Err(Failure::Net(crate::net::NetError::Unreachable)) => (),
                    Err(Failure::Net(error))
                        if error.status() == Some(503) && error.retry_after().is_none() => {}
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(true)
    }

    async fn notice_if_joined(
        &self,
        scope: &Scope,
        pending: &link::Approval,
        device_id: &str,
    ) -> Result<(), Failure> {
        let queued = self
            .with_session(|s| {
                scope.check(s)?;
                let Some(id) = own::delivery_id(s.store.conn())? else {
                    return Ok(false);
                };
                let Some(mls_id) = own::approved(s.store.conn(), &id)?.flatten() else {
                    return Ok(false);
                };
                let Some(group) = s.mls.load_group(&mls_id)?.filter(|group| group.is_active())
                else {
                    return Ok(false);
                };
                let present = crate::mls::members(&group).any(|member| {
                    member.is_ok_and(|(_, leaf)| {
                        leaf.kind == Kind::Device
                            && leaf.identity == scope.identity
                            && leaf.subject_key == pending.subject
                    })
                });
                if !present {
                    return Ok(false);
                }
                s.save(|tx| {
                    if !link::notify_once(tx, &pending.window_id, &pending.subject)? {
                        return Ok(false);
                    }
                    link::name_device(tx, device_id, &pending.device_name)?;
                    crate::own::queue(
                        tx,
                        &Envelope::new(
                            pending.notice_id.clone(),
                            unix_millis(),
                            Body::AccountNotice(AccountNotice::device_linked(
                                pending.device_name.clone(),
                                pending.approved_on.clone(),
                                Some(device_id.to_owned()),
                            )),
                        ),
                    )?;
                    Ok(true)
                })
            })
            .await?;
        if queued {
            self.inner.wake.notify_one();
            self.emit(Event::DevicesChanged);
        }
        Ok(())
    }
}
