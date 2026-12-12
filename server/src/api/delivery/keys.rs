//! Public keys the server hands out (ARCHITECTURE.md D1, D3, D4, D11, §7):
//! key packages and handles; the key-transparency log they are proved by
//! is `key_log`. All of it is public material; a contact token decides who
//! may fetch whose.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use crate::api::problem::{PROBLEM_JSON, Problem};
use crate::auth::extract::{Claimer, Device};
use crate::auth::tokens::unb64;
use crate::error::{ApiError, ApiResult};
use crate::refusal;
use crate::service;
use crate::state::AppState;

use super::key_log::{HeadQuery, LogProof};
use super::{Peer, public_read};

pub const TAG: &str = "Keys and handles";

/// Key packages to publish for one device.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct KeyPackageUpload {
    /// Base64url MLS KeyPackages, 100 at most and 16 KiB each at most. Each
    /// is handed out once, and for 56 days after this upload at most.
    pub key_packages: Vec<String>,
    /// Base64url, built with OpenMLS's `mark_as_last_resort()`. Handed out,
    /// and kept, when the others run out, whatever its age.
    pub last_resort: Option<String>,
}

/// What an upload of key packages leaves waiting.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct KeyPackagesStored {
    /// Fresh key packages of this device that wait to be handed out: those
    /// nobody has claimed and that were uploaded in the last 56 days. The
    /// last resort is not counted.
    pub waiting: u32,
}

/// What a contact token unlocks: everything needed to start a group with
/// one account. It carries no key-log proof: ask
/// `GET /v1/key-log/accounts/{identity_key}` when you choose
/// (`docs/guidelines/keys.md` K6).
#[derive(Serialize, ToSchema)]
pub struct ClaimedKeys {
    /// Base64url Ed25519 public key of the account.
    pub identity_key: String,
    /// Base64url KeyPackages: at most one per device of the account, the
    /// oldest device first. A device with none left is skipped, so there
    /// can be fewer than the account has devices, or none. An own-account
    /// claim also carries one for each agent the account sponsors, after
    /// the devices.
    pub key_packages: Vec<String>,
}

/// A handle and the key behind it.
#[derive(Serialize, ToSchema)]
pub struct HandleRecord {
    /// Without the `@`.
    #[schema(example = "jordan")]
    pub handle: String,
    /// Base64url identity key. Enough to seal a request to it (see First
    /// contact), not enough to message it.
    pub identity_key: String,
    /// The cell that holds the account's mailboxes (D13).
    #[schema(example = "eu1.flareaf.com")]
    pub home: String,
    /// Proof that the log binds this handle to this key: the VRF proof of
    /// the handle, the opening and the inclusion path.
    pub log_proof: LogProof,
}

/// What a take of a handle carries.
#[derive(Deserialize, ToSchema)]
pub struct HandleOpening {
    /// Base64url, 32 bytes: the opening of the commitment, chosen by the
    /// account (`docs/guidelines/keys.md` K6); the same for the binding and
    /// the tombstone that ends it.
    pub opening: String,
}

/// Where the device watches its handle in the key log
/// (`docs/guidelines/keys.md` K6).
#[derive(Serialize, ToSchema)]
pub struct HandleTaken {
    /// Base64url, 32 bytes: the handle's slot, the first 32 bytes of the
    /// VRF output of the handle. Watch the leaves at this slot.
    pub slot: String,
    /// Base64url, 80 bytes: the VRF proof of the handle under the key of
    /// the log's first leaf. Verify it with the handle as the input; the
    /// slot it proves is the one the device watches.
    pub vrf_proof: String,
}

/// Publish key packages
///
/// Tops up the key packages others use to add this device to a group.
/// Agents publish theirs the same way. A device has 500 waiting at most.
/// A key package must be valid for at least 84 days, OpenMLS's default;
/// the server hands out an ordinary one for 56 days after its upload and
/// then deletes it. Upload again whenever fewer than 50 wait (an upload
/// with no packages answers how many do), and replace the last resort at
/// least every 28 days: it is handed out whatever its age. Never upload a
/// package again: while the cell holds it, it keeps its first upload's age,
/// and once swept it would be handed out as new.
#[utoipa::path(
    put,
    path = "/v1/devices/{device_id}/key-packages",
    tag = TAG,
    operation_id = "key_packages_publish",
    params(("device_id" = String, Path, description = "The caller's device.")),
    request_body = KeyPackageUpload,
    responses(
        (status = 200, description = "Stored. A package the server already has is left as it is.", body = KeyPackagesStored),
        (status = 403, description = "The device in the path is not the caller's.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 409, description = "The device would have more than 500 key packages waiting. None of these was stored.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 413, description = "A key package is over 16 KiB.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 422, description = "A key package is empty or not base64url, or there are more than 100.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 2, "status": "decided", "source": "docs/threesix-lineage.md ring 2"}))),
)]
pub async fn key_packages_publish(
    State(app): State<AppState>,
    auth: Device,
    Path(device_id): Path<String>,
    Json(body): Json<KeyPackageUpload>,
) -> ApiResult<Json<KeyPackagesStored>> {
    let waiting = service::keys::publish(&app, &auth, &device_id, body).await?;
    Ok(Json(KeyPackagesStored { waiting }))
}

/// Claim key packages
///
/// Uses a contact token to take one key package from each device of the
/// account that registered it; the claim that is handed something spends
/// a `once` token. This is the only way to get someone else's key
/// packages, so it is the only way to put a conversation in front of them:
/// an invite link carries a token, and a request carries one for the
/// answer (D4). With a token the request is not signed, so the server does
/// not learn who claims. A key package handed out here can be named by a
/// welcome for 30 days after the claim. After that the server no longer
/// knows its reference: claim again.
///
/// A device may also claim for its own account by signing the request
/// instead: it gets one key package for each of the account's other
/// devices and for each agent the account sponsors, which is how a person
/// adds their own laptop or their own agent to a conversation.
#[utoipa::path(
    post,
    path = "/v1/key-packages/claim",
    tag = TAG,
    operation_id = "key_packages_claim",
    responses(
        (status = 200, description = "Keys for the devices of the token's account, or for the other devices of the caller's own account and its agents.", body = ClaimedKeys),
        (status = 401, description = "The token is unknown, spent, reset or expired, or the device signature is not one this cell accepts. Every cause is answered alike.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 403, description = "An agent's signature cannot claim key packages.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("contactToken" = []), ("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 2, "status": "implied", "source": "ARCHITECTURE.md D4"}))),
)]
pub async fn key_packages_claim(
    State(app): State<AppState>,
    claimer: Claimer,
) -> ApiResult<Json<ClaimedKeys>> {
    Ok(Json(service::keys::claim(&app, claimer).await?))
}

/// Look up a handle
///
/// The identity key behind a handle, with its log proof. It lets someone
/// ask to connect (wireframe 3.4) and lets sign-up say a handle is free
/// (1.2). The server has no name or photo to return (§7). The answer is
/// what the log's head says, so a handle taken in the last few seconds is
/// not found yet, and one freed is still found.
#[utoipa::path(
    get,
    path = "/v1/handles/{handle}",
    tag = TAG,
    operation_id = "handle_lookup",
    params(
        ("handle" = String, Path, description = "Without the `@`: 3 to 32 of a-z, 0-9 and _. Anything else is answered 404, though no one can take it either."),
        ("from" = Option<u64>, Query, description = "The log size the client last verified: the head then carries the proof that it extends it."),
    ),
    responses(
        (status = 200, description = "Taken, by this key.", body = HandleRecord),
        (status = 404, description = "No one has this handle.", body = Problem, content_type = PROBLEM_JSON),
        (status = 422, description = "`from` is larger than the log.", body = Problem, content_type = PROBLEM_JSON),
        (status = 429, description = "Too many lookups, heads and probes from this network for now: 600 at once, then 36000 an hour.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(()),
    extensions(("x-flare" = json!({"transport": "https", "ring": 2, "status": "decided", "source": "ARCHITECTURE.md D3, D4"}))),
)]
pub async fn handle_lookup(
    State(app): State<AppState>,
    peer: Peer,
    headers: HeaderMap,
    Path(handle): Path<String>,
    Query(query): Query<HeadQuery>,
) -> ApiResult<Json<HandleRecord>> {
    public_read(&app, &headers, peer)?;
    Ok(Json(
        service::handles::lookup(&app, handle, query.from).await?,
    ))
}

/// Take or change my handle
///
/// One handle per account. Taking a new one frees the old one. Contacts
/// are bound to keys, so nobody already talking to the account notices
/// (wireframe 7.2). The answer names the handle's slot in the key log, so
/// the device watches it from now on. Taking the handle the account holds
/// with the same opening changes nothing; with another, it appends a new
/// binding.
#[utoipa::path(
    put,
    path = "/v1/handles/{handle}",
    tag = TAG,
    operation_id = "handle_take",
    params(("handle" = String, Path, description = "Without the `@`.")),
    request_body = HandleOpening,
    responses(
        (status = 200, description = "It is the account's handle now: the answer is the handle's slot in the key log and the VRF proof of it, which the device verifies and then watches.", body = HandleTaken),
        (status = 403, description = "An agent's signature cannot manage a handle.", body = Problem, content_type = PROBLEM_JSON),
        (status = 409, description = "Someone else has it, or had it in the last 30 days.", body = Problem, content_type = PROBLEM_JSON),
        (status = 422, description = "Not a valid handle: 3 to 32 of a-z, 0-9 and _, and not one the server keeps for itself, or the opening is not 32 bytes.", body = Problem, content_type = PROBLEM_JSON),
        (status = 429, description = "Too many handle changes from this account for now: 3 at once, then 1 an hour.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 2, "status": "decided", "source": "ARCHITECTURE.md D3"}))),
)]
pub async fn handle_take(
    State(app): State<AppState>,
    device: Device,
    Path(handle): Path<String>,
    Json(body): Json<HandleOpening>,
) -> ApiResult<Json<HandleTaken>> {
    let opening = opening(Some(&body.opening))?;
    Ok(Json(
        service::handles::take(&app, &device, handle, opening).await?,
    ))
}

/// Remove my handle
///
/// After this only an invite reaches the account. The handle stays the
/// account's to take back for 30 days, and nobody else's. The opening is
/// in the query, as a `DELETE` carries no content.
#[utoipa::path(
    delete,
    path = "/v1/handles/{handle}",
    tag = TAG,
    operation_id = "handle_remove",
    params(
        ("handle" = String, Path, description = "Without the `@`."),
        ("opening" = String, Query, description = "Base64url, 32 bytes: the opening of the commitment, chosen by the account (`docs/guidelines/keys.md` K6); the same for the binding and the tombstone that ends it."),
    ),
    responses(
        (status = 204, description = "Freed, or it was not the account's."),
        (status = 403, description = "An agent's signature cannot manage a handle.", body = Problem, content_type = PROBLEM_JSON),
        (status = 422, description = "The opening is not 32 bytes, or is absent, or not the opening of the binding.", body = Problem, content_type = PROBLEM_JSON),
        (status = 429, description = "Too many handle changes from this account for now: 3 at once, then 1 an hour.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 2, "status": "decided", "source": "ARCHITECTURE.md D3"}))),
)]
pub async fn handle_remove(
    State(app): State<AppState>,
    device: Device,
    Path(handle): Path<String>,
    Query(query): Query<OpeningQuery>,
) -> ApiResult<StatusCode> {
    let opening = opening(query.opening.as_deref())?;
    service::handles::remove(&app, &device, handle, opening).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The query of `handle_remove`, documented there.
#[derive(Deserialize)]
pub struct OpeningQuery {
    opening: Option<String>,
}

/// An opening as a take or a removal carries it: base64url, 32 bytes.
fn opening(text: Option<&str>) -> ApiResult<[u8; 32]> {
    let bytes = text.and_then(unb64);
    let opening = bytes.and_then(|bytes| <[u8; 32]>::try_from(bytes).ok());
    opening.ok_or(ApiError::Unprocessable(refusal::OPENING))
}

pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(key_packages_publish))
        .routes(routes!(key_packages_claim))
        .routes(routes!(handle_lookup, handle_take, handle_remove))
}
