//! Agents as the server sees them (docs/guidelines/agents.md A1 to A5;
//! ARCHITECTURE.md D8, §6, §7; docs/threesix-lineage.md A1 to A6, A10): a
//! credential its sponsor signed, a delivery token, a rate and a
//! revocation. The server never has the agent's keys or what it reads.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use super::agent_ops::{self, Agent, AgentCredential};
use super::{Peer, network, public_read};
use crate::api::problem::{PROBLEM_JSON, Problem};
use crate::auth::extract::{Asker, Caller, Device, Signed};
use crate::auth::tokens::b64;
use crate::error::ApiResult;
use crate::ratelimit::Class;
use crate::service;
use crate::state::AppState;
use crate::waiters::prefer_wait;

pub const TAG: &str = "Agents";

/// A pairing window to open, from the agent's host.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct NewPairing {
    /// Base64url. The host's opening half of the pairing exchange: public
    /// keys only. The check words are derived from the finished exchange
    /// and the secret half of the code, so a server that swapped a message
    /// would change them.
    pub hello: String,
    /// Base64url SHA-256 of a secret the host keeps. The host presents the
    /// secret in `Flare-Pairing-Claim` to prove later calls are its own.
    pub claim_hash: String,
}

/// A pairing window.
#[derive(Serialize, ToSchema)]
pub struct Pairing {
    /// Unguessable id, known to the host and, after the code is entered,
    /// to the sponsor's device.
    pub pairing_id: String,
    /// The first four digits of the code the host prints. The server picks
    /// them; the host picks the other four and never sends them.
    #[schema(example = "4821")]
    pub code_selector: String,
    /// RFC 3339. A few minutes.
    pub expires_at: String,
    pub state: PairingState,
    /// Base64url, as the host sent it.
    pub hello: String,
    /// Base64url, once the code is entered: the sponsor's half of the
    /// exchange.
    pub answer: Option<String>,
    /// Base64url, once the host has seen the answer: its label, its
    /// machine name (wireframe 5.6) and, for a remote app, the web address
    /// it proved (10.5), sealed to the sponsor's device. The server relays
    /// it and cannot read it.
    pub details: Option<String>,
    /// Base64url, once approved: the signed agent credential, sealed to
    /// the host.
    pub reply: Option<String>,
    /// The agent's id, once approved. An address: its host is the cell the
    /// agent lives on, which is the cell its host talks to from then on.
    pub agent_id: Option<String>,
    /// The agent's delivery token, `flare_<selector>_<secret>`. Present
    /// once, in the first read after approval that carries the host's
    /// `Flare-Pairing-Claim`; the server keeps a hash (ThreeSix A2).
    pub delivery_token: Option<String>,
}

/// Where a pairing stands.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PairingState {
    Waiting,
    /// The sponsor entered the code and left its half.
    Answered,
    /// The host left its sealed details; the sponsor can decide.
    Detailed,
    Approved,
    /// "The words don't match" (wireframe 5.6) or "I didn't start this"
    /// (10.5).
    Refused,
    Expired,
}

/// The sponsor's decision on a pairing.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct PairingDecision {
    pub approve: bool,
    /// Base64url, when approving: see `Pairing.reply`.
    pub reply: Option<String>,
    /// When approving: the public credential to register.
    pub credential: Option<AgentCredential>,
}

/// The sponsor's half of the exchange.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct PairingAnswer {
    /// Base64url.
    pub answer: String,
}

/// What the host tells the sponsor about itself.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct PairingDetails {
    /// Base64url, sealed to the sponsor's device.
    pub details: String,
    /// Base64url. The agent's public key: the key that signs this request,
    /// and the only key the sponsor's credential may name.
    pub agent_key: String,
}

/// Open a pairing window
///
/// `flare agent pair` (wireframe 5.3) and the sign-in page of a host run
/// with `flare mcp --http` (10.4) both start here. The host has made the
/// agent's keys and keeps them; nothing secret is sent.
#[utoipa::path(
    post,
    path = "/v1/pairings",
    tag = TAG,
    operation_id = "pairing_open",
    request_body = NewPairing,
    responses(
        (status = 201, description = "Waiting for a sponsor to enter the code.", body = Pairing),
        (status = 422, description = "`hello` is over 4096 bytes, or `claim_hash` is not 32 bytes.", body = Problem, content_type = PROBLEM_JSON),
        (status = 503, description = "No code is free. Try again.", body = Problem, content_type = PROBLEM_JSON),
    ),
    security(()),
    extensions(("x-flare" = json!({"transport": "https", "ring": 4, "status": "decided", "source": "ARCHITECTURE.md §6 (ThreeSix A10)"}))),
)]
pub async fn pairing_open(
    State(app): State<AppState>,
    peer: Peer,
    headers: HeaderMap,
    Json(body): Json<NewPairing>,
) -> ApiResult<(StatusCode, Json<Pairing>)> {
    // No credentials, and each call holds one of the cell's 1000 codes for
    // ten minutes: limited by network before anything is decoded.
    let network = network(&app, &headers, peer);
    app.limiter
        .check(Class::PairingOpen, &network, app.clock.now())
        .inspect_err(|_| tracing::warn!(code = "limit_pairing_open"))?;
    let pairing = service::pairing::open(&app, body).await?;
    Ok((StatusCode::CREATED, Json(pairing)))
}

/// Find a pairing by its code
///
/// What the app does when the code is typed (wireframe 5.4). The app then
/// leaves its answer, waits for the host's details and shows the check
/// words; a wrong or old code is a 404.
#[utoipa::path(
    get,
    path = "/v1/pairings/codes/{code_selector}",
    tag = TAG,
    operation_id = "pairing_find",
    params(("code_selector" = String, Path, description = "The first four digits of the code.")),
    responses(
        (status = 200, description = "A host is waiting with this code.", body = Pairing),
        (status = 404, description = "\"No agent is waiting with that code.\"", body = Problem, content_type = PROBLEM_JSON),
        (status = 403, description = "An agent's signature cannot pair or manage agents.", body = Problem, content_type = PROBLEM_JSON),
        (status = 429, description = "This account or this network has looked up too many codes: 10 at once, then 60 an hour, found or not.", body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 4, "status": "implied", "source": "ARCHITECTURE.md §6"}))),
)]
pub async fn pairing_find(
    State(app): State<AppState>,
    peer: Peer,
    headers: HeaderMap,
    asker: Asker,
    Path(code): Path<String>,
) -> ApiResult<Json<Pairing>> {
    let network = network(&app, &headers, peer);
    match asker {
        Asker::Device(device) => {
            service::pairing::charge_find(&app, &b64(&device.identity_key), &network)?;
        }
        // The forwarding cell charged the account and the network; here
        // the network is charged again, and the forwarding cell has one
        // budget for all its people, whatever account or network it
        // states (C7).
        Asker::Peer(by) => {
            let at = app.clock.now();
            app.limiter
                .check(Class::PairingFind, &format!("{network}#find"), at)?;
            app.limiter.check(Class::CellPairingFind, &by, at)?;
        }
    }
    Ok(Json(service::pairing::find(&app, code).await?))
}

/// Answer a pairing
///
/// The sponsor's half of the exchange, left once the code is entered. The
/// first answer wins: a second device cannot take over a pairing.
#[utoipa::path(
    put,
    path = "/v1/pairings/{pairing_id}/answer",
    tag = TAG,
    operation_id = "pairing_answer",
    params(("pairing_id" = String, Path, description = "The pairing.")),
    request_body = PairingAnswer,
    responses(
        (status = 204, description = "Left for the host."),
        (status = 403, description = "An agent's signature cannot pair or manage agents.", body = Problem, content_type = PROBLEM_JSON),
        (status = 404, description = "No such pairing.", body = Problem, content_type = PROBLEM_JSON),
        (status = 409, description = "Another device already answered.", body = Problem, content_type = PROBLEM_JSON),
        (status = 410, description = "The window ended.", body = Problem, content_type = PROBLEM_JSON),
        (status = 422, description = "`answer` is over 4096 bytes.", body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 4, "status": "implied", "source": "ARCHITECTURE.md §6, §7"}))),
)]
pub async fn pairing_answer(
    State(app): State<AppState>,
    device: Caller,
    Path(pairing_id): Path<String>,
    Json(body): Json<PairingAnswer>,
) -> ApiResult<StatusCode> {
    device.person()?;
    service::pairing::answer(&app, &device.device_id, &pairing_id, body).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Describe the host
///
/// The host's sealed label and machine name, left after it has the
/// sponsor's answer, so the confirm screen can name what is joining (D12)
/// without the server learning it (§7). The request is signed with the
/// agent's own key, the `agent_key` of the body, over a nonce from
/// `POST /v1/auth/challenges`: `keyid` is that key in base64url. The
/// sponsor can then approve a credential for that key and no other. Its
/// answer carries no `Flare-Nonce`.
#[utoipa::path(
    put,
    path = "/v1/pairings/{pairing_id}/details",
    tag = TAG,
    operation_id = "pairing_details",
    params(
        ("pairing_id" = String, Path, description = "The pairing."),
        ("Flare-Pairing-Claim" = String, Header, description = "The secret whose hash the host gave when it opened the pairing."),
    ),
    request_body = PairingDetails,
    responses(
        (status = 204, description = "Left for the sponsor."),
        (status = 403, description = "The claim is wrong.", body = Problem, content_type = PROBLEM_JSON),
        (status = 404, description = "No such pairing.", body = Problem, content_type = PROBLEM_JSON),
        (status = 409, description = "There is no answer yet, or details were already left.", body = Problem, content_type = PROBLEM_JSON),
        (status = 410, description = "The window ended.", body = Problem, content_type = PROBLEM_JSON),
        (status = 422, description = "`agent_key` is not 32 bytes, or `details` is over 16 KiB.", body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 4, "status": "implied", "source": "ARCHITECTURE.md §6, §7, D12"}))),
)]
pub async fn pairing_details(
    State(app): State<AppState>,
    peer: Peer,
    Signed(signed): Signed,
    Path(pairing_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<PairingDetails>,
) -> ApiResult<StatusCode> {
    // No device yet, and a key costs nothing to make: limited by network
    // before the signature is verified, in a bucket beside the opens'.
    let bucket = format!("{}#details", network(&app, &headers, peer));
    app.limiter
        .check(Class::PairingOpen, &bucket, app.clock.now())
        .inspect_err(|_| tracing::warn!(code = "limit_pairing_details"))?;
    let claim = claim_header(&headers);
    service::pairing::details(&app, &signed, &pairing_id, claim, body).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Approve or refuse a pairing
///
/// The tap on wireframe 5.6 or 10.5. Approving registers the agent and
/// mints its delivery token. The scope the sponsor chose (5.5) is inside
/// the sealed reply and the signed credential, not in this request. Flare
/// for desktop hosting an agent itself (10.2) is host and sponsor's device
/// at once: it runs both halves of the exchange, and no code is shown.
/// Only the device that entered the code decides. If the answer is lost,
/// read the pairing: `approved` with the `reply` this device sent means
/// its approval committed, and its agent is the one in `GET /v1/agents`
/// whose `agent_key` is the key the host proved.
#[utoipa::path(
    put,
    path = "/v1/pairings/{pairing_id}/decision",
    tag = TAG,
    operation_id = "pairing_decide",
    params(("pairing_id" = String, Path, description = "The pairing.")),
    request_body = PairingDecision,
    responses(
        (status = 200, description = "Recorded. When approved, the agent exists.", body = Agent),
        (status = 204, description = "Refused."),
        (status = 403, description = "An agent's signature cannot pair or manage agents.", body = Problem, content_type = PROBLEM_JSON),
        (status = 404, description = "No such pairing.", body = Problem, content_type = PROBLEM_JSON),
        (status = 409, description = "The pairing is not waiting for a decision, another device answered it, the agent's key is already registered, or the account already sponsors 20 live agents.", body = Problem, content_type = PROBLEM_JSON),
        (status = 410, description = "The window ended, or the pairing was already decided (`pairing_ended`): read the pairing to learn which.", body = Problem, content_type = PROBLEM_JSON),
        (status = 413, description = "A key package is over 16 KiB.", body = Problem, content_type = PROBLEM_JSON),
        (status = 422, description = "`reply` or `credential` is missing; the credential is not an agent's, is not signed by the caller's identity key, ends more than 30 days ahead, or is not for the key the host proved; or a key package is empty, not base64url, or one of more than 100.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 4, "status": "decided", "source": "ARCHITECTURE.md §6, D12"}))),
)]
pub async fn pairing_decide(
    State(app): State<AppState>,
    device: Device,
    Path(pairing_id): Path<String>,
    Json(body): Json<PairingDecision>,
) -> ApiResult<Response> {
    device.person()?;
    let decided = service::pairing::decide(&app, &device, &pairing_id, body).await?;
    Ok(match decided {
        Some(agent) => Json(agent).into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    })
}

/// Wait on a pairing
///
/// Held open until the pairing changes or the window ends. The host waits
/// here for the answer ("Waiting for the code…", wireframe 5.3), then for
/// the decision ("Waiting for approval…"); the sponsor's app waits here
/// for the host's details. The delivery token is given once, and only to
/// a read that carries the host's claim.
#[utoipa::path(
    get,
    path = "/v1/pairings/{pairing_id}",
    tag = TAG,
    operation_id = "pairing_wait",
    params(
        ("pairing_id" = String, Path, description = "The pairing."),
        ("Prefer" = Option<String>, Header, description = "`wait=25` holds the answer for up to 25 seconds (RFC 7240)."),
        ("Flare-Pairing-Claim" = Option<String>, Header, description = "Sent by the host. Without it the answer never holds the delivery token."),
        ("after" = Option<String>, Query, description = "The state the caller last saw. The answer is held until the pairing leaves it. Absent means `waiting`."),
    ),
    responses(
        (status = 200, description = "The pairing as it stands.", body = Pairing),
        (status = 403, description = "A claim was sent and it is wrong.", body = Problem, content_type = PROBLEM_JSON),
        (status = 404, description = "No such pairing.", body = Problem, content_type = PROBLEM_JSON),
        (status = 429, description = "Too many lookups, heads and probes from this network for now: 600 at once, then 36000 an hour.", body = Problem, content_type = PROBLEM_JSON),
    ),
    security(()),
    extensions(("x-flare" = json!({"transport": "long-poll", "ring": 4, "status": "implied", "source": "ARCHITECTURE.md §6 (ThreeSix A10)"}))),
)]
pub async fn pairing_wait(
    State(app): State<AppState>,
    peer: Peer,
    Path(pairing_id): Path<String>,
    Query(query): Query<WaitQuery>,
    headers: HeaderMap,
) -> ApiResult<Json<Pairing>> {
    public_read(&app, &headers, peer)?;
    let after = query.after.unwrap_or(PairingState::Waiting);
    let (claim, limit) = (claim_header(&headers), prefer_wait(&headers));
    let wait = service::pairing::wait(&app, &pairing_id, after, claim, limit);
    Ok(Json(wait.await?))
}

/// The query of `pairing_wait`. Its parameter is documented on the
/// operation.
#[derive(Deserialize)]
pub struct WaitQuery {
    after: Option<PairingState>,
}

/// The host's `Flare-Pairing-Claim`, when the request has one.
fn claim_header(headers: &HeaderMap) -> Option<&str> {
    headers.get("flare-pairing-claim")?.to_str().ok()
}

pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(pairing_open))
        .routes(routes!(pairing_find))
        .routes(routes!(pairing_answer))
        .routes(routes!(pairing_details))
        .routes(routes!(pairing_decide))
        .routes(routes!(pairing_wait))
        .merge(agent_ops::router())
}
