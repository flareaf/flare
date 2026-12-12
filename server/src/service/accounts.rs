//! Accounts and devices (docs/guidelines/keys.md K1, K2; ARCHITECTURE.md
//! D3, D5): a device joins when the identity key signed its credential and
//! the device's own key signed the request. Devices are equal: any of an
//! account's devices lists and removes them, itself included, and removing
//! the last one deletes the account (`store::purge`). A suspended account
//! adds no device (`store::enforcement`).

use crate::address::DeviceId;
use crate::api::delivery::accounts::{self as api, NewAccount, NewDevice};
use crate::api::wire::rfc3339;
use crate::auth::credential::{self, CredentialKind};
use crate::auth::extract::Device;
use crate::auth::proved_by;
use crate::auth::signature::SignedRequest;
use crate::auth::tokens::{b64, unb64};
use crate::cells::directory::{announce_home, is_directory};
use crate::cells::handoff;
use crate::error::{ApiError, ApiResult};
use crate::keylog::log::account_leaf;
use crate::ratelimit::Class;
use crate::refusal;
use crate::service::keys::packages;
use crate::service::mailbox::{arrived, uninterrupted};
use crate::state::AppState;
use crate::store::StoreError;
use crate::store::accounts::{DeviceKind, DeviceRow, NewDeviceRow, Registered};
use crate::store::keys::KeyPackage;

/// A registration's answer: the device, and whether it was already there.
pub struct Registration {
    pub device: api::Device,
    pub again: bool,
}

/// Creates an account from its identity key and first device.
pub async fn create(
    app: &AppState,
    signed: &SignedRequest,
    body: NewAccount,
) -> ApiResult<Registration> {
    let (device, key_packages) = checked(app, &body.device)?;
    // The key the body names is the key that vouches, or the caller is
    // asking for an account it did not sign for.
    if unb64(&body.identity_key).as_deref() != Some(&device.identity_key[..]) {
        return Err(ApiError::Unprocessable(refusal::IDENTITY_KEY));
    }
    // Before the store is asked anything: only the holder of the device
    // key learns what is registered.
    proved_by(app, signed, &device.subject_key).await?;
    let made = to_api(&device.device_id, &device.credential, None)?;
    // The directory writes the home and the key-log leaf in the account's
    // own transaction; any other cell tells the directory first, so an
    // account is never made that the log lacks (C6). A repeat announces
    // again and the directory finds the home it has.
    let home = if is_directory(&app.config) {
        let leaf = account_leaf(app, device.identity_key)?;
        Some((app.config.cell_host.clone(), leaf))
    } else {
        announce_home(app, device.identity_key).await?;
        None
    };
    let now = app.clock.unix();
    let created = app.store.account_create(device, key_packages, home, now);
    let created = created.await.map_err(|error| match error {
        StoreError::Conflict => ApiError::Conflict(refusal::ACCOUNT_OR_DEVICE_EXISTS),
        other => other.into(),
    })?;
    registration(created, made)
}

/// Adds a device to the account whose identity key signed its credential.
pub async fn add_device(
    app: &AppState,
    signed: &SignedRequest,
    body: NewDevice,
) -> ApiResult<Registration> {
    let (device, key_packages) = checked(app, &body)?;
    proved_by(app, signed, &device.subject_key).await?;
    // An identity key the cell has never seen vouches for nothing, and gets
    // no bucket: buckets are only made for accounts that exist.
    if !app.store.account_exists(device.identity_key).await? {
        return Err(ApiError::Unprocessable(refusal::CREDENTIAL));
    }
    // A suspended account gets no new device to sign with.
    if app.store.account_suspended(device.identity_key).await? {
        return Err(ApiError::Forbidden(refusal::ACCOUNT_SUSPENDED));
    }
    // Per account, and only for whoever holds both keys: nobody empties
    // another account's bucket by naming its identity key.
    let account = b64(&device.identity_key);
    app.limiter
        .check(Class::DeviceAdd, &account, app.clock.now())?;
    let made = to_api(&device.device_id, &device.credential, None)?;
    let added = app.store.device_add(device, key_packages, app.clock.unix());
    let added = added.await;
    let added = added.map_err(|error| match error {
        // An identity key the cell has never seen vouches for nothing.
        StoreError::NotFound => ApiError::Unprocessable(refusal::CREDENTIAL),
        StoreError::Conflict => ApiError::Conflict(refusal::DEVICE_EXISTS),
        other => other.into(),
    })?;
    registration(added, made)
}

/// The answer to a registration: the device just made, or the one the same
/// key registered before, as the cell holds it.
fn registration(done: Registered, made: api::Device) -> ApiResult<Registration> {
    Ok(match done {
        Registered::New(_) => Registration {
            device: made,
            again: false,
        },
        Registered::Again(row) => Registration {
            device: to_api(&row.device_id, &row.credential, row.last_seen_at)?,
            again: true,
        },
    })
}

/// The devices of the caller's account.
pub async fn list(app: &AppState, caller: &Device) -> ApiResult<Vec<api::Device>> {
    caller.person()?;
    let rows = app.store.device_list(caller.identity_key).await?;
    let device = |row: DeviceRow| to_api(&row.device_id, &row.credential, row.last_seen_at);
    rows.into_iter().map(device).collect()
}

/// Removes a device of the caller's account and closes its mailbox: a
/// stream it has open ends. Another account's device is answered like one
/// that does not exist, so the caller learns nothing about an id that is
/// not its own.
pub async fn remove(app: &AppState, caller: &Device, device_id: &str) -> ApiResult<()> {
    caller.person()?;
    let missing = ApiError::NotFound(refusal::DEVICE);
    let device_id: DeviceId = device_id.parse().map_err(|_| missing)?;
    if !device_id.is_local(&app.config) {
        return Err(missing);
    }
    let (app, identity_key, now) = (app.clone(), caller.identity_key, app.clock.unix());
    uninterrupted(async move {
        let removed = app.store.device_remove(identity_key, device_id, now);
        let mailbox_id = removed.await?.ok_or(missing)?;
        // The extractor refuses the device's next request; a stream it
        // opened before is woken here, reads once more and finds its
        // device gone.
        arrived(&app, mailbox_id);
        handoff::kick(&app);
        Ok(())
    })
    .await
}

/// The row for a device whose credential passes (K2): a device's, signed by
/// the identity key in it, and not ended. The device gets a new id. With it
/// come its key packages, each under its reference.
fn checked(app: &AppState, body: &NewDevice) -> ApiResult<(NewDeviceRow, Vec<KeyPackage>)> {
    let refuse = ApiError::Unprocessable(refusal::CREDENTIAL);
    let envelope = unb64(&body.credential).ok_or(refuse)?;
    let credential = credential::parse(&envelope).map_err(|_| refuse)?;
    if credential.kind != CredentialKind::Device {
        return Err(refuse);
    }
    if credential
        .not_after
        .is_some_and(|end| end <= app.clock.unix())
    {
        return Err(refuse);
    }
    let key_packages = packages(app, &body.key_packages)?;
    let device_id =
        DeviceId::new(&app.config.cell_host).map_err(|_| ApiError::Internal("device id"))?;
    let device = NewDeviceRow {
        device_id,
        identity_key: credential.identity_key,
        kind: DeviceKind::Device,
        subject_key: credential.subject_key,
        credential: envelope,
        not_after: credential.not_after,
    };
    Ok((device, key_packages))
}

fn to_api(
    device_id: &DeviceId,
    credential: &[u8],
    last_seen_at: Option<i64>,
) -> ApiResult<api::Device> {
    Ok(api::Device {
        device_id: device_id.to_string(),
        credential: b64(credential),
        last_seen_at: last_seen_at.map(rfc3339).transpose()?,
    })
}
