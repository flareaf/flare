//! Link back only a quiet registered device, with the readmission ordered
//! in the private own group before any chat group (ARCHITECTURE.md D5, §8;
//! docs/guidelines/envelopes.md E4 and keys.md K2, K12).

use std::sync::Arc;

use openmls::prelude::MlsGroup;
use rusqlite::{Connection, OptionalExtension};

use super::changes::RelinkDevice;
use crate::clock::unix_seconds;
use crate::codec::{b64url, unb64url};
use crate::engine::Core;
use crate::groups::{claim::AddedPackage, signed_claim};
use crate::net::NetError;
use crate::session::{Failure, Net, Session};
use crate::store::{StoreError, outbox, own};
use crate::sync::commit::CommitIntent;
use crate::tokens::key_package_ref;

impl Core {
    pub async fn relink_device(&self, device_id: &str) -> RelinkDevice {
        let _change = self.inner.device_change.lock().await;
        match self.try_relink_device(device_id).await {
            Ok(outcome) => outcome,
            Err(Failure::Net(NetError::Unreachable)) => RelinkDevice::Unreachable,
            Err(Failure::Net(error)) if error.status() == Some(429) => RelinkDevice::RateLimited,
            Err(_) => RelinkDevice::Failed,
        }
    }

    async fn try_relink_device(&self, device_id: &str) -> Result<RelinkDevice, Failure> {
        let scope = self.device_scope().await?;
        if scope.own_id == device_id {
            return Ok(RelinkDevice::ThisDevice);
        }
        if crate::link::address_host(device_id) != Some(scope.net.client.cell().host.as_str()) {
            return Ok(RelinkDevice::NotFound);
        }
        let roster = scope.roster().await?;
        let Some(target) = roster
            .into_iter()
            .find(|candidate| candidate.device_id == device_id)
        else {
            return Ok(RelinkDevice::Removed);
        };
        let mut admission = self.inner.own_admission.lock().await;
        if admission.waiting().is_some() {
            return Ok(RelinkDevice::RateLimited);
        }
        if !self.reach_ready_for_link().await {
            return Ok(RelinkDevice::Pending);
        }
        let (id, marker) = match self
            .with_session(|session| plan(session, &scope.net, &target.subject_key))
            .await?
        {
            Plan::State(state) => return Ok(state),
            Plan::Claim(id, marker) => (id, marker),
        };
        let claimed = match signed_claim(&scope.net).await {
            Ok(claimed) if claimed.identity_key == b64url(&scope.identity) => claimed,
            Ok(_) => return Err(Failure::State),
            Err(error) => {
                admission.defer(&error);
                return Err(error);
            }
        };
        let queued = self
            .with_session(|session| {
                let Plan::Claim(current, held) = plan(session, &scope.net, &target.subject_key)?
                else {
                    return Ok(false);
                };
                if current != id || held != marker {
                    return Ok(false);
                }
                let package = claimed.key_packages.into_iter().find_map(|encoded| {
                    let bytes = unb64url(&encoded)?;
                    let package = session
                        .mls
                        .claimed_person_package(&bytes, &scope.identity)
                        .ok()?;
                    if package.last_resort()
                        || package.leaf_node().signature_key().as_slice() != target.subject_key
                    {
                        return None;
                    }
                    Some(AddedPackage {
                        identity: claimed.identity_key.clone(),
                        bytes: encoded,
                        server_ref: key_package_ref(&bytes, &scope.net.client.cell().host),
                    })
                });
                let Some(package) = package else {
                    return Ok(false);
                };
                session.save(|tx| {
                    outbox::queue_intent(
                        tx,
                        &id,
                        &CommitIntent::Readmit {
                            package,
                            subject: b64url(&target.subject_key),
                            marker,
                        },
                        unix_seconds(),
                    )
                })?;
                Ok(true)
            })
            .await?;
        if queued {
            self.inner.wake.notify_one();
        }
        Ok(RelinkDevice::Pending)
    }
}

enum Plan {
    Claim(String, u64),
    State(RelinkDevice),
}

fn plan(session: &Session, net: &Arc<Net>, subject: &[u8; 32]) -> Result<Plan, Failure> {
    if !Arc::ptr_eq(net, &session.net) || session.net.access_lost() {
        return Err(Failure::State);
    }
    let conn = session.store.conn();
    let Some(id) = own::delivery_id(conn)? else {
        return Ok(Plan::State(RelinkDevice::Pending));
    };
    let Some(mls_id) = own::approved(conn, &id)?.flatten() else {
        return Ok(Plan::State(RelinkDevice::Pending));
    };
    let Some(group) = session.mls.load_group(&mls_id)?.filter(MlsGroup::is_active) else {
        return Ok(Plan::State(RelinkDevice::Pending));
    };
    if group
        .members()
        .any(|leaf| leaf.signature_key.as_slice() == subject)
    {
        return Ok(Plan::State(RelinkDevice::Linked));
    }
    let Some(marker) = quiet_marker(conn, subject)? else {
        return Ok(Plan::State(RelinkDevice::Removed));
    };
    if outbox::commit_waiting(conn, &id)? {
        return Ok(Plan::State(RelinkDevice::Pending));
    }
    Ok(Plan::Claim(id, marker))
}

pub(crate) fn quiet_marker(conn: &Connection, key: &[u8; 32]) -> Result<Option<u64>, StoreError> {
    let marker: Option<i64> = conn
        .prepare_cached(
            "SELECT at FROM quiet_devices WHERE leaf_key = ?1 AND reason = 'quiet'
         AND NOT EXISTS (SELECT 1 FROM pending_device_removals WHERE leaf_key = ?1)",
        )?
        .query_row([key], |row| row.get(0))
        .optional()?;
    marker
        .map(|at| u64::try_from(at).map_err(|_| StoreError::Db))
        .transpose()
}
