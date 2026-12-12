//! The `deviceSignature` scheme (docs/guidelines/keys.md K1; ARCHITECTURE.md
//! §4, §5; docs/guidelines/cells.md C8; docs/guidelines/delivery.md D9): the
//! one place a request signature becomes a caller. The key is looked up by
//! the id the signature names; a removed device and an agent whose
//! credential has ended are refused like a signature that is wrong, and a
//! device or agent of an account the operator suspended with
//! `account_suspended` once its signature is proven. A request it proves is
//! answered with the device's next nonce. A request a
//! verified peer forwarded carries the peer's statement of the person's
//! device it authenticated instead: with its account only on a handle
//! write (`Device`), the device alone where the home needs it (`Caller`),
//! or nothing at all (`Asker`).

use axum::extract::FromRequestParts;
use axum::http::request::Parts;

use crate::address::DeviceId;
use crate::auth::{NO_KEY, signature, signed_target, spend_with_next, verify_signed};
use crate::cells::forward::{Forwarded, ForwardedAuth};
use crate::error::{ApiError, ApiResult};
use crate::ratelimit::Class;
use crate::refusal;
use crate::state::AppState;
use crate::store::accounts::{DeviceKind, DeviceRow};

/// The device or agent that signed the request.
pub struct Device {
    pub device_id: DeviceId,
    /// The account it belongs to; for an agent, the account that sponsors
    /// it.
    pub identity_key: [u8; 32],
    pub kind: DeviceKind,
    /// Where its items are queued. Never put in a response. `0` for a
    /// device a peer stated: its mailbox is not on this cell.
    pub mailbox_id: i64,
}

impl Device {
    /// Refuses an agent where only a person's device may act.
    pub fn person(&self) -> ApiResult<()> {
        match self.kind {
            DeviceKind::Device => Ok(()),
            DeviceKind::Agent => Err(ApiError::Forbidden(refusal::AGENTS_MAY_NOT)),
        }
    }
}

impl FromRequestParts<AppState> for Device {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, app: &AppState) -> Result<Self, ApiError> {
        // The signature on a forwarded request is the peer's and names no
        // device: the statement does (C8), and names the account only
        // where the directory checks it.
        if let Some(auth) = parts.extensions.get::<ForwardedAuth>() {
            let identity_key = auth
                .identity_key
                .ok_or(ApiError::Forbidden(refusal::STATEMENT_NAMES_NO_ACCOUNT))?;
            return Ok(Device {
                device_id: auth.device_id.clone(),
                identity_key,
                kind: DeviceKind::Device,
                mailbox_id: 0,
            });
        }
        authenticate_device(app, parts).await
    }
}

/// The device or agent that signed, where its account does not matter: a
/// forwarded request names the device and never its account (D9).
pub struct Caller {
    pub device_id: DeviceId,
    pub kind: DeviceKind,
    /// As `Device::mailbox_id`.
    pub mailbox_id: i64,
}

impl Caller {
    /// Refuses an agent where only a person's device may act.
    pub fn person(&self) -> ApiResult<()> {
        match self.kind {
            DeviceKind::Device => Ok(()),
            DeviceKind::Agent => Err(ApiError::Forbidden(refusal::AGENTS_MAY_NOT)),
        }
    }
}

impl FromRequestParts<AppState> for Caller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, app: &AppState) -> Result<Self, ApiError> {
        if let Some(auth) = parts.extensions.get::<ForwardedAuth>() {
            return Ok(Caller {
                device_id: auth.device_id.clone(),
                kind: DeviceKind::Device,
                mailbox_id: 0,
            });
        }
        let device = authenticate_device(app, parts).await?;
        Ok(Caller {
            device_id: device.device_id,
            kind: device.kind,
            mailbox_id: device.mailbox_id,
        })
    }
}

/// Who asks where a forward states no device: a person's device by its own
/// signature, or the peer cell that forwarded the request, which charged
/// the account and checked it is a person's (C7, D9).
pub enum Asker {
    Device(Device),
    /// The forwarding cell's host.
    Peer(String),
}

impl FromRequestParts<AppState> for Asker {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, app: &AppState) -> Result<Self, ApiError> {
        if let Some(Forwarded { by }) = parts.extensions.get::<Forwarded>() {
            return Ok(Asker::Peer(by.clone()));
        }
        let device = authenticate_device(app, parts).await?;
        device.person()?;
        Ok(Asker::Device(device))
    }
}

/// The device or agent whose signature the request carries, for this
/// cell. Forwarding calls it for a request it proxies (C7).
pub(crate) async fn authenticate_device(app: &AppState, parts: &mut Parts) -> ApiResult<Device> {
    // One answer for every failure: a caller cannot tell an unknown id
    // from a removed device or a wrong signature.
    let refuse = ApiError::Unauthorized(refusal::SIGNATURE);
    let uri = signed_target(app, &parts.headers, &parts.uri).ok_or(refuse)?;
    let signed = signature::parse(&parts.method, &uri, &parts.headers).map_err(|_| refuse)?;
    let device_id: DeviceId = signed.keyid.parse().map_err(|_| refuse)?;
    if !device_id.is_local(&app.config) {
        return Err(refuse);
    }
    let row = app.store.device_get(device_id).await?;
    let now = app.clock.unix();
    let live =
        |row: &DeviceRow| row.removed_at.is_none() && row.not_after.is_none_or(|end| end > now);
    let Some(row) = row.filter(live) else {
        // What a live device's request costs, spent on nobody: how long
        // the answer takes must not say whether the id is one.
        let _ = signed.verify(&NO_KEY, now);
        return Err(refuse);
    };
    verify_signed(app, &signed, &row.subject_key)?;
    // An agent's proven signature on a cell without agents is refused
    // before its nonce is spent (docs/guidelines/agents.md A7).
    if row.kind == DeviceKind::Agent {
        crate::service::agents::offered(app)?;
    }
    // A suspended account's proven signature is refused with its own code,
    // before its nonce is spent (`store::enforcement`).
    if row.suspended {
        return Err(ApiError::Forbidden(refusal::ACCOUNT_SUSPENDED));
    }
    // After the signature, before the nonce is spent: a request that fails
    // to prove itself takes no token, so nobody empties another device's
    // bucket, and one over the rate costs no write. `keyid` is the row's id
    // as text.
    app.limiter
        .check(Class::DeviceRequests, &signed.keyid, app.clock.now())?;
    // The nonce is spent, and when the answer can carry one, the same write
    // makes the next.
    spend_with_next(app, parts, &signed, true).await?;
    Ok(Device {
        device_id: row.device_id,
        identity_key: row.identity_key,
        kind: row.kind,
        mailbox_id: row.mailbox_id,
    })
}
