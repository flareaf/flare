//! Stop cell access, then retire just the authenticated device leaf in MLS.
//! The exact id/key pair is saved before DELETE and remains as a tombstone
//! across later chats and Welcomes (ARCHITECTURE.md D5, §4; envelopes.md E4).

use std::sync::Arc;

use reqwest::Method;

use super::changes::RemoveDevice;
use super::list::{RegisteredDevice, registered_devices};
use crate::engine::Core;
use crate::net::NetError;
use crate::outcome::Event;
use crate::session::{Failure, Net, Session};
use crate::store::leaves::{self, DeviceRemoval};

const PAGE: usize = 8;

pub(super) struct Scope {
    pub net: Arc<Net>,
    pub identity: [u8; 32],
    pub own_id: String,
}

impl Scope {
    pub fn check(&self, session: &Session) -> Result<(), Failure> {
        if Arc::ptr_eq(&self.net, &session.net) && !session.net.access_lost() {
            Ok(())
        } else {
            Err(Failure::State)
        }
    }

    pub async fn roster(&self) -> Result<Vec<RegisteredDevice>, Failure> {
        registered_devices(&self.net, &self.identity).await
    }
}

impl Core {
    pub(super) async fn device_scope(&self) -> Result<Scope, Failure> {
        self.with_session(|session| {
            if session.net.access_lost() {
                return Err(Failure::State);
            }
            Ok(Scope {
                own_id: session.net.device_id().ok_or(Failure::State)?,
                net: Arc::clone(&session.net),
                identity: session.identity,
            })
        })
        .await
    }

    pub async fn remove_device(&self, device_id: &str) -> RemoveDevice {
        let _turn = self.inner.device_change.lock().await;
        match self.try_remove_device(device_id).await {
            Ok(status) => status,
            Err(Failure::Net(NetError::Unreachable)) => RemoveDevice::Unreachable,
            Err(Failure::Net(error)) if error.status() == Some(429) => RemoveDevice::RateLimited,
            Err(Failure::Net(error)) if matches!(error.status(), Some(401 | 403)) => {
                RemoveDevice::Refused
            }
            Err(_) => RemoveDevice::Failed,
        }
    }

    /// The deletion runner already holds `device_change`. An auth refusal
    /// for a sibling is not evidence that the sibling was removed.
    pub(crate) async fn remove_other_devices_for_deletion(&self) -> Result<(), Failure> {
        let scope = self.device_scope().await?;
        for target in scope.roster().await? {
            if target.device_id != scope.own_id {
                match self.try_remove_device(&target.device_id).await? {
                    RemoveDevice::Removed | RemoveDevice::Removing | RemoveDevice::NotFound => (),
                    _ => return Err(Failure::State),
                }
            }
        }
        if scope.roster().await?.len() != 1 {
            return Err(Failure::State);
        }
        Ok(())
    }

    async fn try_remove_device(&self, device_id: &str) -> Result<RemoveDevice, Failure> {
        let scope = self.device_scope().await?;
        if scope.own_id == device_id {
            return Ok(RemoveDevice::ThisDevice);
        }
        if crate::link::address_host(device_id) != Some(scope.net.client.cell().host.as_str()) {
            return Ok(RemoveDevice::NotFound);
        }
        let planned = self
            .with_session(|session| {
                scope.check(session)?;
                Ok(leaves::removal_get(session.store.conn(), device_id)?)
            })
            .await?;
        let planned = if let Some(planned) = planned {
            planned
        } else {
            let Some(target) = scope
                .roster()
                .await?
                .into_iter()
                .find(|item| item.device_id == device_id)
            else {
                return Ok(RemoveDevice::NotFound);
            };
            let planned = self
                .with_session(|session| {
                    scope.check(session)?;
                    session.save(|tx| leaves::removal_prepare(tx, device_id, &target.subject_key))
                })
                .await?;
            self.emit(Event::DevicesChanged);
            planned
        };
        self.inner.maintenance_wake.notify_one();
        self.finish_device_removal(&scope, &planned).await
    }

    /// Repeat only DELETES with durable exact intent, never missing ids
    /// supplied by the host. A missing row after ambiguous I/O must be
    /// corroborated by the freshly authenticated roster.
    async fn finish_device_removal(
        &self,
        scope: &Scope,
        target: &DeviceRemoval,
    ) -> Result<RemoveDevice, Failure> {
        if !target.access_revoked {
            let reply = scope
                .net
                .signed(
                    Method::DELETE,
                    &format!("/v1/devices/{}", target.device_id),
                    None,
                    &[],
                )
                .await;
            match reply {
                Ok(reply) if reply.status == 204 => (),
                Ok(_) => return Err(NetError::Unexpected.into()),
                Err(Failure::Net(error))
                    if matches!(error, NetError::Unreachable) || error.status() == Some(404) =>
                {
                    let roster = scope.roster().await?;
                    if let Some(held) = roster
                        .iter()
                        .find(|item| item.device_id == target.device_id)
                    {
                        if held.subject_key != target.leaf_key {
                            return Err(NetError::Unexpected.into());
                        }
                        return Err(error.into());
                    }
                }
                Err(error) => return Err(error),
            }
        }
        let (changed, pending) = self
            .with_session(|session| {
                scope.check(session)?;
                super::maintenance::journal_revocation(session, target)
            })
            .await?;
        if changed || pending {
            self.inner.wake.notify_one();
            self.emit(Event::DevicesChanged);
        }
        Ok(if pending {
            RemoveDevice::Removing
        } else {
            RemoveDevice::Removed
        })
    }

    /// Called by the maintenance task, independent of the followed stream.
    pub(super) async fn resume_device_removals(&self, after: &mut String) -> Result<bool, Failure> {
        let Ok(_turn) = self.inner.device_change.try_lock() else {
            return Ok(false);
        };
        let scope = self.device_scope().await?;
        let rows = self
            .with_session(|session| {
                scope.check(session)?;
                Ok(leaves::removals_pending(session.store.conn(), after, PAGE)?)
            })
            .await?;
        let more = rows.len() == PAGE;
        for pending in &rows {
            self.finish_device_removal(&scope, pending).await?;
            after.clone_from(&pending.device_id);
        }
        if !more {
            after.clear();
        }
        Ok(more)
    }
}
