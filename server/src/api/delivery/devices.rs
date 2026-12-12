//! What a device asks of the server besides messages (ARCHITECTURE.md D5,
//! D12, §4, §5; docs/guidelines/keys.md K8; docs/guidelines/push.md P1 to
//! P4; docs/guidelines/delivery.md D14; ring 7): a window to be linked
//! through, a push token to be woken by, and TURN credentials for a call.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use crate::api::problem::{PROBLEM_JSON, Problem};
use crate::auth::extract::{Caller, Device};
use crate::auth::tokens::b64;
use crate::error::{ApiError, ApiResult};
use crate::push::unifiedpush::TargetError;
use crate::ratelimit::Class;
use crate::refusal;
use crate::service;
use crate::state::AppState;
use crate::store::push::Provider;
use crate::waiters::prefer_wait;

use super::{Peer, network, public_read};

pub const TAG: &str = "Linking, push and calls";

/// The longest UnifiedPush target a device may register, in bytes.
const MAX_TARGET_BYTES: usize = 2048;
/// The longest APNs device token, in hex digits.
const MAX_APNS_TARGET: usize = 200;
/// The longest FCM registration token.
const MAX_FCM_TARGET: usize = 4096;

/// A link window: a short-lived drop box between a new device and an
/// existing one.
#[derive(Serialize, ToSchema)]
pub struct LinkWindow {
    /// Unguessable. The new device shows it in its QR code, next to its
    /// public key and the name it will go by; neither of those reaches the
    /// server.
    pub window_id: String,
    /// RFC 3339.
    pub expires_at: String,
    pub state: LinkState,
    /// Base64url, present once `state` is `offered`. Sealed to the new
    /// device's key: the identity key and the device credential it signed
    /// (§4).
    pub sealed: Option<String>,
}

/// Where a link window stands.
#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum LinkState {
    Waiting,
    Offered,
    Expired,
}

/// What an existing device leaves for the new one.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct LinkOffer {
    /// Base64url, sealed to the new device's key.
    pub sealed: String,
}

/// Where to send wakes for a device.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct PushRegistration {
    pub provider: PushProvider,
    /// The APNs device token, the FCM registration token, or the
    /// UnifiedPush endpoint URL.
    pub target: String,
}

/// Who carries the wake.
#[derive(Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PushProvider {
    /// Apple Push Notification service, over its HTTP/2 provider API.
    Apns,
    /// Firebase Cloud Messaging, HTTP v1.
    Fcm,
    /// A distributor the person chose, for Android without Google.
    Unifiedpush,
}

/// Short-lived credentials for a TURN relay.
#[derive(Serialize, ToSchema)]
pub struct TurnCredentials {
    /// `stun:`, `turn:` and `turns:` URLs: UDP first, TCP and TLS on 443
    /// for networks that block UDP. Nothing else is passed on.
    pub urls: Vec<String>,
    pub username: String,
    pub credential: String,
    /// Seconds the credentials last: 3600. A call that lasts longer mints
    /// again before they end.
    pub ttl: u32,
}

/// Open a link window
///
/// The new device's first call (wireframe 6.2). It has no account yet, so
/// nothing is signed.
#[utoipa::path(
    post,
    path = "/v1/link-windows",
    tag = TAG,
    operation_id = "link_window_open",
    responses((status = 201, description = "Waiting to be scanned.", body = LinkWindow)),
    security(()),
    extensions(("x-flare" = json!({"transport": "https", "ring": 5, "status": "implied", "source": "ARCHITECTURE.md D5, D12"}))),
)]
pub async fn link_window_open(
    State(app): State<AppState>,
    peer: Peer,
    headers: HeaderMap,
) -> ApiResult<(StatusCode, Json<LinkWindow>)> {
    // No credentials and a row for each call: limited by network.
    let network = network(&app, &headers, peer);
    app.limiter
        .check(Class::LinkWindowOpen, &network, app.clock.now())
        .inspect_err(|_| tracing::warn!(code = "limit_link_window_open"))?;
    let window = service::windows::open(&app).await?;
    Ok((StatusCode::CREATED, Json(window)))
}

/// Wait to be linked
///
/// Held open until an existing device leaves its offer or the window ends.
/// The new device then registers itself with Add a device.
#[utoipa::path(
    get,
    path = "/v1/link-windows/{window_id}",
    tag = TAG,
    operation_id = "link_window_wait",
    params(
        ("window_id" = String, Path, description = "The window."),
        ("Prefer" = Option<String>, Header, description = "`wait=25` holds the answer for up to 25 seconds (RFC 7240)."),
    ),
    responses(
        (status = 200, description = "The window as it stands.", body = LinkWindow),
        (status = 404, description = "No such window.", body = Problem, content_type = PROBLEM_JSON),
        (status = 429, description = "Too many lookups, heads and probes from this network for now: 600 at once, then 36000 an hour.", body = Problem, content_type = PROBLEM_JSON),
    ),
    security(()),
    extensions(("x-flare" = json!({"transport": "long-poll", "ring": 5, "status": "implied", "source": "ARCHITECTURE.md D5, D12"}))),
)]
pub async fn link_window_wait(
    State(app): State<AppState>,
    peer: Peer,
    Path(window_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Json<LinkWindow>> {
    // Unsigned, and each holds a connection for up to 25 seconds.
    public_read(&app, &headers, peer)?;
    let limit = prefer_wait(&headers);
    Ok(Json(service::windows::wait(&app, &window_id, limit).await?))
}

/// Leave a link offer
///
/// The existing device's answer after the person confirms on wireframe
/// 6.3. The server relays one sealed blob. The history delay (24 hours as
/// drawn; open question 11) and the notice to every other device (6.4,
/// 6.5) are between the account's own devices, end-to-end.
#[utoipa::path(
    put,
    path = "/v1/link-windows/{window_id}/offer",
    tag = TAG,
    operation_id = "link_window_offer",
    params(("window_id" = String, Path, description = "The window scanned from the new device.")),
    request_body = LinkOffer,
    responses(
        (status = 204, description = "Left for the new device."),
        (status = 403, description = "An agent's signature cannot link a device.", body = Problem, content_type = PROBLEM_JSON),
        (status = 404, description = "No such window.", body = Problem, content_type = PROBLEM_JSON),
        (status = 409, description = "An offer was already left.", body = Problem, content_type = PROBLEM_JSON),
        (status = 410, description = "The window ended.", body = Problem, content_type = PROBLEM_JSON),
        (status = 422, description = "`sealed` is not acceptable.", body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 5, "status": "implied", "source": "ARCHITECTURE.md D12, §4"}))),
)]
pub async fn link_window_offer(
    State(app): State<AppState>,
    device: Caller,
    Path(window_id): Path<String>,
    Json(body): Json<LinkOffer>,
) -> ApiResult<StatusCode> {
    // Linking is confirmed on a person's device (D12): an agent holds no
    // identity key to sign the new device's credential with.
    device.person()?;
    service::windows::offer(&app, &window_id, &body.sealed).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Register for wakes
///
/// The server's side of wireframe 1.8. A wake is the same fixed payload
/// for every message: no sender, no conversation, no text, no count. The
/// phone then drains its mailbox, decrypts and writes the notification
/// itself. Desktop and the CLI hold the mailbox stream open instead; an
/// agent is refused: it holds the mailbox stream open. A device closes its
/// followed stream before it is suspended, so the next arrival wakes it. A
/// drain (`follow=false`) is not an open stream. A device registers on its
/// own cell, and the target is kept there alone.
#[utoipa::path(
    put,
    path = "/v1/devices/{device_id}/push",
    tag = TAG,
    operation_id = "push_register",
    params(("device_id" = String, Path, description = "The caller's device.")),
    request_body = PushRegistration,
    responses(
        (status = 204, description = "Wakes go here from now on."),
        (status = 403, description = "Not the caller's device, or an agent.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 422, description = "The provider is not set up on this cell, or the target is not one it will send to: an APNs token of hex digits, even in length and at most 200; an FCM token of letters, digits, '_', ':' and '-', at most 4,096; a UnifiedPush https URL, port 443 or 1024 and up, at most 2,048 bytes, whose host resolves to public addresses only.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 429, description = "Over this device's registrations: 10 at once, 10 an hour.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 503, description = "The UnifiedPush target's host could not be looked up now: the cell is resolving as many as it may.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 6, "status": "decided", "source": "ARCHITECTURE.md §5"}))),
)]
pub async fn push_register(
    State(app): State<AppState>,
    device: Device,
    Path(device_id): Path<String>,
    Json(body): Json<PushRegistration>,
) -> ApiResult<StatusCode> {
    own_device(&device, &device_id)?;
    let device_id = device.device_id.to_string();
    app.limiter
        .check(Class::PushRegister, &device_id, app.clock.now())?;
    let provider = match body.provider {
        PushProvider::Apns => Provider::Apns,
        PushProvider::Fcm => Provider::Fcm,
        PushProvider::Unifiedpush => Provider::UnifiedPush,
    };
    if !app.push.offers(provider) {
        return Err(ApiError::Unprocessable(refusal::PUSH_PROVIDER_NOT_SET_UP));
    }
    // One code and one detail for every target refused: the answer says
    // nothing of how the cell resolved a host.
    let invalid = ApiError::Unprocessable(refusal::PUSH_TARGET_INVALID);
    if !target_ok(provider, &body.target) {
        return Err(invalid);
    }
    if provider == Provider::UnifiedPush {
        match app.push.check_target(&body.target).await {
            Ok(_) => {}
            Err(TargetError::Busy) => {
                return Err(ApiError::Unavailable(refusal::PUSH_TARGET_UNAVAILABLE));
            }
            Err(_) => return Err(invalid),
        }
    }
    app.store.push_set(device_id, provider, body.target).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Whether `target` has a form `provider` takes (docs/guidelines/push.md
/// P3): a target no provider would take is refused here, not sent.
fn target_ok(provider: Provider, target: &str) -> bool {
    let (longest, allowed): (usize, fn(u8) -> bool) = match provider {
        Provider::Apns => (MAX_APNS_TARGET, |byte| byte.is_ascii_hexdigit()),
        Provider::Fcm => (MAX_FCM_TARGET, |byte| {
            byte.is_ascii_alphanumeric() || b"_:-".contains(&byte)
        }),
        Provider::UnifiedPush => (MAX_TARGET_BYTES, |_| true),
    };
    let even = provider != Provider::Apns || target.len().is_multiple_of(2);
    !target.is_empty() && target.len() <= longest && even && target.bytes().all(allowed)
}

/// Stop wakes
///
/// "Not now" on wireframe 1.8, or the permission taken back later.
#[utoipa::path(
    delete,
    path = "/v1/devices/{device_id}/push",
    tag = TAG,
    operation_id = "push_unregister",
    params(("device_id" = String, Path, description = "The caller's device.")),
    responses(
        (status = 204, description = "No more wakes."),
        (status = 403, description = "Not the caller's device, or an agent.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 6, "status": "implied", "source": "ARCHITECTURE.md §5"}))),
)]
pub async fn push_unregister(
    State(app): State<AppState>,
    device: Device,
    Path(device_id): Path<String>,
) -> ApiResult<StatusCode> {
    own_device(&device, &device_id)?;
    app.store.push_delete(device.device_id.to_string()).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// A person's device naming itself. The caller is always this cell's own
/// device: `authenticate_device` refuses another cell's, and no peer may
/// forward these routes (`forward::ROUTES` has no row for them).
fn own_device(device: &Device, device_id: &str) -> ApiResult<()> {
    device.person()?;
    if device_id != device.device_id.to_string() {
        return Err(ApiError::Forbidden(refusal::NOT_YOUR_DEVICE));
    }
    Ok(())
}

/// Get TURN credentials
///
/// All the server does for a call (wireframe 2.6). The offer, the answer
/// and the ICE candidates are messages inside the conversation, so the
/// server does not know a call is being set up; audio and video are
/// WebRTC, relayed through TURN only when a direct path fails, with keys
/// from the MLS group. The relay provider is told nothing that names the
/// device; an account mints 20 at once and 60 an hour, each good for an
/// hour, and a failed mint is not counted; an agent mints none
/// (docs/guidelines/delivery.md D14).
#[utoipa::path(
    post,
    path = "/v1/calls/turn-credentials",
    tag = TAG,
    operation_id = "turn_credentials",
    responses(
        (status = 201, description = "Credentials for one call.", body = TurnCredentials),
        (status = 403, description = "An agent: calls are a person's.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 429, description = "Over this account's relay credentials: 20 at once, 60 an hour.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 503, description = "Calls are not set up on this server, or the relay provider did not answer with usable credentials.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 7, "status": "implied", "source": "docs/threesix-lineage.md ring 7"}))),
)]
pub async fn turn_credentials(
    State(app): State<AppState>,
    device: Device,
) -> ApiResult<(StatusCode, Json<TurnCredentials>)> {
    device.person()?;
    // Every device of the account shares the bucket; its key stays in the
    // limiter and never reaches the provider.
    let account = b64(&device.identity_key);
    app.limiter
        .check(Class::TurnMint, &account, app.clock.now())?;
    // A mint that failed gave nothing to pay for: its token goes back.
    let minted = app.turn.mint().await.inspect_err(|_| {
        let now = app.clock.now();
        app.limiter.refund(Class::TurnMint, &account, 1, now);
    })?;
    Ok((StatusCode::CREATED, Json(minted)))
}

pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(link_window_open))
        .routes(routes!(link_window_wait))
        .routes(routes!(link_window_offer))
        .routes(routes!(push_register, push_unregister))
        .routes(routes!(turn_credentials))
}
