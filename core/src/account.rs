//! Making an account on this device and publishing it: keys first, made
//! and kept locally; then a registration signed by the device key that can
//! be sent again after a lost answer and gets the same device back; then the
//! key packages others claim to start a chat (docs/guidelines/app.md F3;
//! docs/guidelines/keys.md K1, K2, K12; roadmap task 07b; the ring 1 brief).

mod state;

use std::sync::Arc;
use std::time::Duration;

use reqwest::Method;
use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use crate::clock::unix_seconds;
use crate::codec::b64url;
use crate::engine::{Core, Loaded};
use crate::link::{Roster, register};
use crate::lock::WriterLock;
use crate::mls::Mls;
use crate::net::{Body, NetError};
use crate::outcome::{CreateKeys, Event, Me, Publish};
use crate::secrets::SecretError;
use crate::session::{Failure, Session};
use crate::store::account::{self, KeyPackageRow, Registration};
use crate::store::{Store, StoreError};
use crate::text::clean_name;
use crate::tokens::key_package_ref;
use crate::vault::Vault;

/// Ordinary key packages made at a time, and the count below which more are
/// made. Each chat someone starts with this device uses one.
pub(crate) const BATCH: usize = 20;
const LOW: usize = 10;
/// K12: the last resort is replaced at least this often.
const LAST_RESORT_DAYS: u64 = 28;
/// K12: the cell hands out an ordinary package for 56 days after its upload
/// (`PACKAGE_FRESH_DAYS` in server/src/store/keys.rs). `created_at` is when
/// it was made, never after its upload, so this errs toward refilling early.
pub(crate) const PACKAGE_FRESH_DAYS: u64 = 56;

/// Whether an ordinary package made at `created_at` is still within the
/// cell's serving window at `now` (K12).
fn served(created_at: u64, now: u64) -> bool {
    now.saturating_sub(created_at) < PACKAGE_FRESH_DAYS * 86_400
}

#[derive(Serialize)]
struct NewAccount<'a> {
    identity_key: String,
    device: NewDevice<'a>,
}

#[derive(Serialize)]
struct NewDevice<'a> {
    credential: String,
    key_packages: &'a [String],
}

#[derive(Deserialize)]
pub(crate) struct Device {
    pub device_id: String,
    pub credential: String,
}

#[derive(Serialize)]
struct Upload<'a> {
    key_packages: &'a [String],
    last_resort: Option<String>,
}

pub(crate) fn new_packages(
    mls: &Mls,
    host: &str,
    ordinary: usize,
    last_resort: bool,
) -> Result<Vec<KeyPackageRow>, Failure> {
    let mut rows = Vec::new();
    for index in 0..ordinary + usize::from(last_resort) {
        let resort = index == ordinary;
        let (bytes, mls_ref) = mls.key_package(resort)?;
        rows.push(KeyPackageRow {
            server_ref: key_package_ref(&bytes, host),
            mls_ref,
            bytes,
            last_resort: resort,
            withdrawn: false,
            created_at: 0,
        });
    }
    Ok(rows)
}

impl Core {
    /// Makes the account's keys on this device (wireframe 1.3). Nothing
    /// reaches the server here.
    pub async fn create_keys(&self, raw_name: &str) -> CreateKeys {
        let Some(name) = clean_name(raw_name) else {
            return CreateKeys::InvalidName;
        };
        let (mut guard, loaded) = self.session().await;
        match loaded {
            Loaded::Ready => return CreateKeys::Exists,
            Loaded::Locked => return CreateKeys::Locked,
            Loaded::Unavailable => return CreateKeys::Failed,
            Loaded::None => {}
        }
        let Ok(writer) = guard.writer() else {
            return CreateKeys::Failed;
        };
        let vault = Vault::generate();
        // The keychain first: if it does not hold the keys, nothing else is
        // written, and an inaccessible keychain is never written over.
        match self.write_vault(&vault, &writer).await {
            Ok(()) => {}
            Err(SecretError::Locked) => return CreateKeys::Locked,
            Err(SecretError::Unavailable) => return CreateKeys::Failed,
        }
        match self.start_account(&vault, &name, &writer) {
            Ok(session) => {
                *guard = Some(session);
                CreateKeys::Created
            }
            Err(_) => CreateKeys::Failed,
        }
    }

    pub(crate) fn start_account(
        &self,
        vault: &Vault,
        name: &str,
        writer: &WriterLock,
    ) -> Result<Session, Failure> {
        let path = self.db_path();
        Store::remove(&path, writer).map_err(|_| Failure::Store)?;
        let store = Store::open_locked(&path, &vault.store_key, writer)?;
        let cell = self.signup_cell();
        let mut session =
            Session::fresh(vault, store, cell.clone(), self.inner.maintenance.clone())?;
        let host = &cell.host;
        let rows = new_packages(&session.mls, host, BATCH, true)?;
        let now = unix_seconds();
        session.save(|tx| {
            account::insert(tx, name, host, now)?;
            account::set_cell_base(tx, &cell)?;
            for row in &rows {
                account::key_package_insert(tx, row, now)?;
            }
            Ok(())
        })?;
        self.bind_cell(&cell, Some(&self.signup_name_for(host)));
        Ok(session)
    }

    /// Publishes the account (wireframe 1.3's last step). Sent again after
    /// a lost answer, it is answered with the device the cell already made.
    /// `identity_key`, `account_or_device_exists`, `credential`, `device_exists`,
    /// `too_many_key_packages`, `key_package_invalid` and `key_package_too_large`
    /// all mean the account was refused; there is no distinct recovery per code.
    pub async fn publish(&self) -> Publish {
        self.publish_turn(false).await.unwrap_or(Publish::Failed)
    }

    /// With `linked_only`, `None` unless, within this publication turn, the
    /// session is a confirmed link install still waiting to register: an
    /// erase and `create_keys` between a check and the turn cannot make a
    /// resume publish a new ordinary account.
    pub(crate) async fn publish_turn(&self, linked_only: bool) -> Option<Publish> {
        let Ok(mut retry) = self.inner.publication.try_lock() else {
            return Some(Publish::Busy);
        };
        if retry.is_some_and(|after| after > Instant::now()) {
            return Some(Publish::RateLimited);
        }
        Some(match self.try_publish(linked_only).await {
            Ok(publish) => publish?,
            Err(Failure::Net(NetError::Unreachable)) => Publish::Unreachable,
            Err(Failure::Net(e)) if matches!(e.status(), Some(409 | 413 | 422)) => Publish::Refused,
            Err(Failure::Net(e)) if e.status() == Some(429) => {
                *retry = Some(
                    Instant::now()
                        + Duration::from_secs(e.retry_after().unwrap_or(2).clamp(1, 86_400)),
                );
                Publish::RateLimited
            }
            Err(Failure::Net(e)) if e.status() == Some(503) => Publish::Busy,
            Err(_) => Publish::Failed,
        })
    }

    async fn try_publish(&self, linked_only: bool) -> Result<Option<Publish>, Failure> {
        let (net, identity, registration, envelope, waiting) = {
            let (guard, loaded) = self.session().await;
            let (Loaded::Ready, Some(session)) = (loaded, guard.as_ref()) else {
                return if linked_only {
                    Ok(None)
                } else {
                    Err(Failure::State)
                };
            };
            let account = session.account()?;
            if linked_only
                && !(matches!(account.registration, Registration::Device)
                    && account.device_id.is_none()
                    && !account.access_lost)
            {
                return Ok(None);
            }
            if account.access_lost {
                return Err(Failure::State);
            }
            if account.device_id.is_some() {
                return Ok(Some(Publish::Ready { me: me(&account) }));
            }
            let waiting: Vec<KeyPackageRow> = account::key_packages_waiting(session.store.conn())?
                .into_iter()
                .filter(|row| !row.last_resort)
                .collect();
            (
                Arc::clone(&session.net),
                session.identity,
                account.registration,
                session.mls.envelope()?,
                waiting,
            )
        };
        let packages: Vec<String> = waiting.iter().map(|row| b64url(&row.bytes)).collect();
        let body = NewDevice {
            credential: b64url(&envelope),
            key_packages: &packages,
        };
        let (device, status, info) = match registration {
            Registration::Account => {
                let info = Roster::read(&net.client).await?;
                let reply = net
                    .client
                    .signed(
                        &net.registration_signer(),
                        Method::POST,
                        "/v1/accounts",
                        Some(Body::json(&NewAccount {
                            identity_key: b64url(&identity),
                            device: body,
                        })?),
                        &[],
                    )
                    .await?;
                (reply.json::<Device>()?, reply.status, Some(info))
            }
            Registration::Device => {
                // The intent's exact deterministic envelope and sorted ordinary
                // package rows are durable. Refill cannot run before the id is known.
                let (device, reply) =
                    register::register(&net, Body::json(&body)?, &body.credential).await?;
                (device, reply.status, None)
            }
        };
        let refs: Vec<String> = waiting.into_iter().map(|row| row.server_ref).collect();
        let account = {
            let mut guard = self.inner.session.lock().await;
            let session = guard.as_mut().ok_or(Failure::State)?;
            if !Arc::ptr_eq(&session.net, &net) {
                return Err(Failure::State);
            }
            session.save(|tx| {
                if let Some(info) = &info {
                    account::set_server(tx, &info.server, &info.hosts())?;
                }
                account::set_device(tx, &device.device_id)?;
                // 200 confirms the device id only. The first registration
                // may already have spent some of these one-time packages.
                if status == 201 {
                    account::key_packages_uploaded(tx, &refs)
                } else {
                    account::key_packages_withdraw(tx, &refs)
                }
            })?;
            net.set_device_id(&device.device_id);
            session.account()?
        };
        // The rest of the packages go now if they can, or when the mailbox
        // next opens: the account is published either way.
        let _ = self.refill().await;
        self.inner.wake.notify_one();
        self.inner.own_wake.notify_one();
        self.inner.legacy_wake.notify_one();
        self.inner.approving.wake.notify_one();
        self.inner.maintenance_wake.notify_one();
        self.inner.key_log_wake.notify_one();
        if matches!(registration, Registration::Device) {
            self.emit(Event::DevicesChanged);
        }
        Ok(Some(Publish::Ready { me: me(&account) }))
    }

    /// Keeps enough key packages on the cell (K12): drops the ones a
    /// Welcome used, makes more when few fresh ones are left, replaces an old last
    /// resort, and uploads whatever the cell has not confirmed.
    pub(crate) async fn refill(&self) -> Result<(), Failure> {
        let (net, ordinary, last_resort) = {
            let mut guard = self.inner.session.lock().await;
            let session = guard.as_mut().ok_or(Failure::State)?;
            if !session.net.registered() {
                return Err(Failure::State);
            }
            let account = session.account()?;
            let rows = account::key_packages_all(session.store.conn())?;
            let now = unix_seconds();
            let mut used = Vec::new();
            let mut left = 0;
            let mut fresh_resort = false;
            for row in &rows {
                if row.last_resort {
                    fresh_resort |= now.saturating_sub(row.created_at) < LAST_RESORT_DAYS * 86_400
                        && session.mls.current(&row.bytes);
                } else if session.mls.holds_key_package(&row.mls_ref) {
                    left += usize::from(
                        !row.withdrawn
                            && served(row.created_at, now)
                            && (session.agent.is_none() || session.mls.current(&row.bytes)),
                    );
                } else {
                    used.push(row.server_ref.clone());
                }
            }
            let ordinary = if left < LOW { BATCH } else { 0 };
            let new = new_packages(&session.mls, &account.cell_host, ordinary, !fresh_resort)?;
            let old_resorts: Vec<String> = if fresh_resort {
                Vec::new()
            } else {
                rows.iter()
                    .filter(|row| row.last_resort)
                    .map(|row| row.server_ref.clone())
                    .collect()
            };
            session.save(|tx| {
                for server_ref in used.iter().chain(&old_resorts) {
                    account::key_package_delete(tx, server_ref)?;
                }
                for row in &new {
                    account::key_package_insert(tx, row, now)?;
                }
                Ok::<(), StoreError>(())
            })?;
            // An aged package stays in the store, so a Welcome for one claimed
            // before it aged still opens, but it is not sent: the cell would
            // serve it for a whole window from upload, past its MLS lifetime, and an
            // offline backlog would outgrow the cell's per-upload limit.
            let waiting = account::key_packages_waiting(session.store.conn())?;
            let (resort, ordinary): (Vec<_>, Vec<_>) = waiting
                .into_iter()
                .filter(|row| row.last_resort || served(row.created_at, now))
                .partition(|row| row.last_resort);
            (
                std::sync::Arc::clone(&session.net),
                ordinary,
                resort.into_iter().next(),
            )
        };
        if ordinary.is_empty() && last_resort.is_none() {
            return Ok(());
        }
        let packages: Vec<String> = ordinary.iter().map(|row| b64url(&row.bytes)).collect();
        let body = Upload {
            key_packages: &packages,
            last_resort: last_resort.as_ref().map(|row| b64url(&row.bytes)),
        };
        let device_id = net.device_id().ok_or(Failure::State)?;
        let path = format!("/v1/devices/{device_id}/key-packages");
        net.signed(Method::PUT, &path, Some(Body::json(&body)?), &[])
            .await?;
        let mut done: Vec<String> = ordinary.into_iter().map(|row| row.server_ref).collect();
        done.extend(last_resort.map(|row| row.server_ref));
        let mut guard = self.inner.session.lock().await;
        let session = guard.as_mut().ok_or(Failure::State)?;
        if !session.owns_active_net(&net) {
            return Err(Failure::State);
        }
        session.save(|tx| account::key_packages_uploaded(tx, &done))?;
        Ok(())
    }
}

pub(crate) fn me(account: &account::Account) -> Me {
    Me {
        name: account.name.clone(),
        server: account
            .server
            .clone()
            .unwrap_or_else(|| account.cell_host.clone()),
    }
}
