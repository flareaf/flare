//! Accounts, devices and the challenge they sign (ARCHITECTURE.md D3, D5,
//! D12, §4, §5): an account is an identity key; a device is a key that
//! identity key signed. An account has no phone number, email, password or
//! session.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use crate::api::problem::{PROBLEM_JSON, Problem};
use crate::api::wire::rfc3339;
use crate::auth::extract::{Device as Caller, Signed};
use crate::auth::nonce::NextNonce;
use crate::auth::signature::NONCE_TTL_SECS;
use crate::auth::tokens::{b64, random};
use crate::error::ApiResult;
use crate::ratelimit::Class;
use crate::service;
use crate::service::accounts::Registration;
use crate::state::AppState;

use super::{Peer, network};

pub const TAG: &str = "Accounts and devices";

/// A nonce for the `deviceSignature` scheme.
#[derive(Serialize, ToSchema)]
pub struct Challenge {
    /// Base64url, 32 random bytes. Becomes the `nonce` parameter of the
    /// request signature.
    pub nonce: String,
    /// RFC 3339. The nonce is refused after this.
    pub expires_at: String,
}

/// A new account and its first device.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct NewAccount {
    /// Base64url Ed25519 public key. This is the account (D3).
    pub identity_key: String,
    /// The first device.
    pub device: NewDevice,
}

/// A device joining an account.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct NewDevice {
    /// Base64url. The device's MLS credential: its public key, signed by
    /// the account's identity key (§4). The signature is the proof that
    /// the account wants this device; the request's own signature, by the
    /// key in the credential, is the proof that the caller is that device.
    pub credential: String,
    /// Base64url MLS KeyPackages, so others can add the device to groups:
    /// 100 at most, 16 KiB each at most.
    pub key_packages: Vec<String>,
}

/// A device as the server knows it. Its name ("iPhone 17") is not here: it
/// travels between the account's own devices, end-to-end.
#[derive(Serialize, ToSchema)]
pub struct Device {
    /// Opaque id.
    pub device_id: String,
    /// Base64url. The public credential.
    pub credential: String,
    /// RFC 3339. When it last opened its mailbox stream, or the last hour
    /// it had one open; `null` before its first read. Wireframe 6.1 draws
    /// it; a device silent for 30 days leaves its groups (§8).
    pub last_seen_at: Option<String>,
}

/// Get a challenge
///
/// A nonce to sign. Every `deviceSignature` request is an RFC 9421 HTTP
/// message signature by the device key that covers the method, the target
/// URI, the body digest (RFC 9530) and one of these nonces. There is no
/// session to steal. A nonce signs one request and lasts 5 minutes. The
/// answer to a request a device signature proved carries the device's next
/// nonce in `Flare-Nonce`, so a device needs a challenge only to register,
/// when it has no nonce kept, or when the one it kept has ended.
#[utoipa::path(
    post,
    path = "/v1/auth/challenges",
    tag = TAG,
    operation_id = "auth_challenge",
    responses((status = 201, description = "A fresh nonce.", body = Challenge)),
    security(()),
    extensions(("x-flare" = json!({"transport": "https", "ring": 2, "status": "decided", "source": "ARCHITECTURE.md §5"}))),
)]
pub async fn challenge(
    State(app): State<AppState>,
    peer: Peer,
    headers: HeaderMap,
) -> ApiResult<(StatusCode, Json<Challenge>)> {
    // No credentials and a row for each call: limited by network.
    let network = network(&app, &headers, peer);
    app.limiter
        .check(Class::ChallengeCreate, &network, app.clock.now())
        .inspect_err(|_| tracing::warn!(code = "limit_challenge_create"))?;
    let nonce = b64(&random::<32>());
    let expires_at = app.clock.unix() + NONCE_TTL_SECS;
    app.store
        .challenge_create(nonce.clone(), expires_at, None)
        .await?;
    let expires_at = rfc3339(expires_at)?;
    Ok((StatusCode::CREATED, Json(Challenge { nonce, expires_at })))
}

/// Create an account
///
/// Publishes an identity key and its first device. The identity key enters
/// the key-transparency log (D11). The request is signed by the device key
/// in the credential; its `keyid` is that key in base64url, because the
/// device has no id yet. The server asks for nothing else: it takes no
/// number, email or name. The name and photo of wireframe 1.2 never reach
/// it. The device id comes only in the answer: keep the device key and the
/// credential until the answer is stored. The same body sent again, signed
/// by the same key over a new nonce, is safe and answers 200 with the same
/// device.
#[utoipa::path(
    post,
    path = "/v1/accounts",
    tag = TAG,
    operation_id = "account_create",
    request_body = NewAccount,
    responses(
        (status = 201, description = "The account exists and the device has a mailbox.", body = Device),
        (status = 200, description = "This device key is already a device of this account: that device, as the cell holds it. Nothing is written and the key packages sent again are not stored. A retry still counts against the network's 10 at once and 60 an hour.", body = Device),
        (status = 409, description = "The identity key is registered with another device key, or the device key is registered to another account or to a device that was removed, or the identity key's account lives on another cell.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 413, description = "A key package is over 16 KiB.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 422, description = "The credential is not a device's, has ended, or is not signed by `identity_key`; or a key package is empty, not base64url, or one of more than 100.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 429, description = "Too many accounts from this network for now.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 503, description = "The directory cell did not answer, so no account was made. Send again later.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 2, "status": "implied", "source": "ARCHITECTURE.md D3, §4"}))),
)]
pub async fn account_create(
    State(app): State<AppState>,
    peer: Peer,
    headers: HeaderMap,
    slot: Option<Extension<NextNonce>>,
    Signed(signed): Signed,
    Json(body): Json<NewAccount>,
) -> ApiResult<(StatusCode, Json<Device>)> {
    // Before the signature is verified: a new key costs nothing to make,
    // so the limit is the network's, and it bounds the verifying too.
    let network = network(&app, &headers, peer);
    app.limiter
        .check(Class::AccountCreate, &network, app.clock.now())
        .inspect_err(|_| tracing::warn!(code = "limit_account_create"))?;
    let made = service::accounts::create(&app, &signed, body).await?;
    registered(&app, slot, made).await
}

/// List my devices
///
/// The devices of the caller's account (wireframe 6.1). Agents are not
/// devices and are listed under Agents.
#[utoipa::path(
    get,
    path = "/v1/devices",
    tag = TAG,
    operation_id = "device_list",
    responses(
        (status = 200, description = "Every device the identity key has signed and not removed.", body = [Device]),
        (status = 403, description = "An agent's signature cannot manage devices.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 2, "status": "implied", "source": "ARCHITECTURE.md D5"}))),
)]
pub async fn device_list(
    State(app): State<AppState>,
    auth: Caller,
) -> ApiResult<Json<Vec<Device>>> {
    Ok(Json(service::accounts::list(&app, &auth).await?))
}

/// Add a device
///
/// Registers a device whose credential the identity key signed: the last
/// step of linking (wireframe 6.3). The new device sends the request
/// itself, signed by the device key in the credential; its `keyid` is
/// that key in base64url, because the device has no id yet. The caller
/// needs no session: the identity
/// key's signature on the credential says the account wants the device,
/// and the request's signature says the caller is that device. The
/// account's other devices learn of it from the MLS commits that add it,
/// and tell the person (D12). The device id comes only in the answer:
/// keep the device key and the credential until the answer is stored.
/// The same body sent again, signed by the same key over a new nonce, is
/// safe and answers 200 with the same device.
#[utoipa::path(
    post,
    path = "/v1/devices",
    tag = TAG,
    operation_id = "device_add",
    request_body = NewDevice,
    responses(
        (status = 201, description = "The device has a mailbox.", body = Device),
        (status = 200, description = "This device key is already a device of this account: that device, as the cell holds it. Nothing is written and the key packages sent again are not stored.", body = Device),
        (status = 409, description = "The device key is registered to another account, or to a device that was removed.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 413, description = "A key package is over 16 KiB.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 422, description = "The credential is not a device's, has ended, or is not signed by an identity key this cell knows; or a key package is empty, not base64url, or one of more than 100.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 429, description = "Too many devices added from this network, or to this account, for now: 20 at once from a network, then 60 an hour; 5 at once to an account, then 6 an hour.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 2, "status": "implied", "source": "ARCHITECTURE.md D5, D6"}))),
)]
pub async fn device_add(
    State(app): State<AppState>,
    peer: Peer,
    headers: HeaderMap,
    slot: Option<Extension<NextNonce>>,
    Signed(signed): Signed,
    Json(body): Json<NewDevice>,
) -> ApiResult<(StatusCode, Json<Device>)> {
    // Before the signature is verified: both keys cost nothing to make, so
    // the network's limit bounds the verifying and the nonce's write.
    let network = network(&app, &headers, peer);
    app.limiter
        .check(Class::DeviceAddNetwork, &network, app.clock.now())
        .inspect_err(|_| tracing::warn!(code = "limit_device_add"))?;
    let made = service::accounts::add_device(&app, &signed, body).await?;
    registered(&app, slot, made).await
}

/// A registration's answer: 201 for a device just made, 200 for one the
/// same key had registered, with the device's first nonce, so its first
/// request needs no challenge.
async fn registered(
    app: &AppState,
    slot: Option<Extension<NextNonce>>,
    made: Registration,
) -> ApiResult<(StatusCode, Json<Device>)> {
    if let Some(Extension(slot)) = slot {
        slot.first(app, made.device.device_id.clone()).await;
    }
    let status = if made.again {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    Ok((status, Json(made.device)))
}

/// Remove a device
///
/// Any device of the account may remove any device of it, itself included
/// (D5). The server stops accepting the removed device's signature, deletes
/// its mailbox and key packages and ends its open stream; the caller also
/// commits its removal in every group, which is what stops it reading
/// (wireframe 6.6).
#[utoipa::path(
    delete,
    path = "/v1/devices/{device_id}",
    tag = TAG,
    operation_id = "device_remove",
    params(("device_id" = String, Path, description = "The device to remove.")),
    responses(
        (status = 204, description = "Removed."),
        (status = 403, description = "An agent's signature cannot manage devices.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 404, description = "No such device on this account.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 2, "status": "decided", "source": "ARCHITECTURE.md D5, §4"}))),
)]
pub async fn device_remove(
    State(app): State<AppState>,
    auth: Caller,
    Path(device_id): Path<String>,
) -> ApiResult<StatusCode> {
    service::accounts::remove(&app, &auth, &device_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(challenge))
        .routes(routes!(account_create))
        .routes(routes!(device_list, device_add))
        .routes(routes!(device_remove))
}
