//! The key-transparency log (ARCHITECTURE.md D11, §7; docs/guidelines/keys.md K5, K6): heads, leaves and an account's proof.
//!
//! Everything here is public: a leaf names no handle and no key, and only
//! someone who asks for an account by its key learns what ties its leaf to
//! it. The directory answers; another cell forwards.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use crate::api::problem::{PROBLEM_JSON, Problem};
use crate::auth::tokens::unb64;
use crate::error::{ApiError, ApiResult};
use crate::keylog;
use crate::ratelimit::Class;
use crate::refusal;
use crate::state::AppState;

use super::keys::TAG;
use super::{Peer, network, public_read};

/// A key-transparency proof: the leaf at `index`, the leaf's position in
/// the log, is in the tree `head` signs. The leaf is rebuilt from the slot
/// the VRF proof gives and the commitment `opening` and the identity key
/// make (`contracts/key_log.json`).
#[derive(Serialize, ToSchema)]
pub struct LogProof {
    /// The signed head the proof is against.
    pub head: LogHead,
    /// Where the leaf is in the log, from 0.
    pub index: u64,
    /// Base64url hashes: the inclusion path, from the leaf's sibling up.
    pub inclusion: Vec<String>,
    /// Base64url, 80 bytes: the VRF proof of the name; its output's first
    /// 32 bytes are the leaf's slot.
    pub vrf_proof: String,
    /// Base64url, 32 bytes: what the leaf's commitment opens with, beside
    /// the identity key.
    pub opening: String,
}

/// The signed head of the key-transparency log: every leaf appended up to
/// `as_of`, which is a few seconds before the answer.
#[derive(Serialize, ToSchema)]
pub struct LogHead {
    /// How many entries the log has.
    pub size: u64,
    /// Base64url root hash.
    pub root: String,
    /// The time the head describes. Its Unix seconds are signed with it.
    #[schema(example = "2026-09-01T12:00:00Z")]
    pub as_of: String,
    /// Base64url signature by the directory cell's key (the cell
    /// `GET /v1/cell` names as `directory`) over the size, the root and
    /// `as_of` (`contracts/key_log.json`).
    pub signature: String,
    /// Base64url hashes proving this head extends the head of size `from`:
    /// empty when `from` is absent, 0 or the size.
    pub consistency: Vec<String>,
    /// Base64url public key of the directory's VRF (RFC 9381,
    /// ECVRF-EDWARDS25519-SHA512-TAI): the key of the log's first leaf. A
    /// client compares it with that leaf's and refuses a head that names
    /// another.
    pub vrf_key: String,
}

/// A page of the log's leaves.
#[derive(Serialize, ToSchema)]
pub struct LeavesPage {
    /// The position of the first leaf.
    pub start: u64,
    /// Base64url, 65 bytes each: the kind, the slot and the commitment.
    pub leaves: Vec<String>,
    /// Base64url hashes: the roots of the complete subtrees of the first
    /// `start` leaves, largest first.
    pub frontier: Vec<String>,
    /// The settled head the page answers from.
    pub head: LogHead,
}

/// Key-transparency log head
///
/// The signed head, with a proof that it extends the head the client last
/// saw. Clients check it on their own, which is what makes "verified" in
/// the wireframes automatic (D11). It covers what was appended up to a few
/// seconds ago (K6).
#[utoipa::path(
    get,
    path = "/v1/key-log/head",
    tag = TAG,
    operation_id = "key_log_head",
    params(("from" = Option<u64>, Query, description = "The log size the client last verified.")),
    responses(
        (status = 200, description = "The current head.", body = LogHead),
        (status = 422, description = "`from` is larger than the log.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 429, description = "Too many lookups, heads and probes from this network for now: 600 at once, then 36000 an hour.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(()),
    extensions(("x-flare" = json!({"transport": "https", "ring": 2, "status": "implied", "source": "ARCHITECTURE.md D11"}))),
)]
pub async fn key_log_head(
    State(app): State<AppState>,
    peer: Peer,
    headers: HeaderMap,
    Query(query): Query<HeadQuery>,
) -> ApiResult<Json<LogHead>> {
    public_read(&app, &headers, peer)?;
    Ok(Json(keylog::log::head(&app, query.from).await?))
}

/// Leaves of the key-transparency log
///
/// Every leaf from `start`, at most `count` (1 to 1024, 1024 when absent),
/// up to the settled head, which comes with them, and `frontier`, the
/// roots of the complete subtrees of the first `start` leaves, largest
/// first. A leaf is base64url of its kind (1 account, 2 handle binding, 3
/// tombstone, 4 the VRF key), its 32-byte slot and its 32-byte commitment:
/// it names no handle and no key. Leaf 0 is the directory's VRF key: take
/// it with `start=0&count=1` and prove it with `GET
/// /v1/key-log/head?from=1`. A client keeps the frontier of the size it
/// last verified, takes the new leaves every 10 minutes while open, merges
/// them into that frontier and checks they lead to the head's root, and
/// checks every leaf at its own handle's slot (`docs/guidelines/keys.md`
/// K6). The served `frontier` is only for a client that holds a verified
/// head of size `start` and no frontier: it takes it only when folding it
/// gives that head's root. A page costs one token per 64 leaves it
/// holds, at least 1.
#[utoipa::path(
    get,
    path = "/v1/key-log/leaves",
    tag = TAG,
    operation_id = "key_log_leaves",
    params(
        ("start" = u64, Query, description = "The position of the first leaf: the size the client last verified."),
        ("count" = Option<u64>, Query, description = "The most leaves to answer, 1 to 1024; 1024 when absent."),
    ),
    responses(
        (status = 200, description = "The leaves, the frontier before them and the settled head.", body = LeavesPage),
        (status = 422, description = "`count` is 0 or over 1024, or `start` is past the head.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 429, description = "Too many leaves from this network for now: a page costs one token per 64 leaves, at least 1; 600 tokens at once, then 36000 an hour.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(()),
    extensions(("x-flare" = json!({"transport": "https", "ring": 2, "status": "decided", "source": "ARCHITECTURE.md D11"}))),
)]
pub async fn key_log_leaves(
    State(app): State<AppState>,
    peer: Peer,
    headers: HeaderMap,
    Query(query): Query<LeavesQuery>,
) -> ApiResult<Json<LeavesPage>> {
    let network = network(&app, &headers, peer);
    let now = app.clock.now();
    // One token before any read; the rest of the page's price after it,
    // the first given back when the rest is refused, so `Retry-After`
    // stays the wait for the whole price.
    app.limiter.check(Class::KeyLogLeaves, &network, now)?;
    let cost = keylog::leaves::cost(&app, query.start, query.count).await?;
    if cost > 1
        && let Err(refused) = app
            .limiter
            .check_cost(Class::KeyLogLeaves, &network, cost - 1, now)
    {
        app.limiter.refund(Class::KeyLogLeaves, &network, 1, now);
        return Err(refused);
    }
    Ok(Json(
        keylog::leaves::page(&app, query.start, query.count).await?,
    ))
}

/// An account's leaf
///
/// The proof that the log holds the account with this identity key: the
/// leaf's index, its audit path, the VRF proof and the opening, under the
/// settled head; with `from`, the head carries the proof that it extends
/// the log of that size. It proves that the log holds the key, not who
/// owns it. A claim carries no proof: ask here, when you choose.
#[utoipa::path(
    get,
    path = "/v1/key-log/accounts/{identity_key}",
    tag = TAG,
    operation_id = "key_log_account",
    params(
        ("identity_key" = String, Path, description = "Base64url, 32 bytes: the account's identity key."),
        ("from" = Option<u64>, Query, description = "The log size the client last verified: the head then carries the proof that it extends it."),
    ),
    responses(
        (status = 200, description = "The account's leaf is in the log.", body = LogProof),
        (status = 404, description = "No account leaf for this key in the settled log: none, or one made in the last few seconds.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 422, description = "Not a base64url 32-byte key, or `from` is past the head.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 429, description = "Too many lookups, heads and probes from this network for now: 600 at once, then 36000 an hour.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(()),
    extensions(("x-flare" = json!({"transport": "https", "ring": 2, "status": "decided", "source": "ARCHITECTURE.md D11"}))),
)]
pub async fn key_log_account(
    State(app): State<AppState>,
    peer: Peer,
    headers: HeaderMap,
    Path(identity_key): Path<String>,
    Query(query): Query<HeadQuery>,
) -> ApiResult<Json<LogProof>> {
    public_read(&app, &headers, peer)?;
    let key = unb64(&identity_key).and_then(|bytes| <[u8; 32]>::try_from(bytes).ok());
    let key = key.ok_or(ApiError::Unprocessable(refusal::IDENTITY_KEY))?;
    let proof = keylog::log::account_proof(&app, key, query.from).await?;
    Ok(Json(
        proof.ok_or(ApiError::NotFound(refusal::NO_SUCH_ACCOUNT))?,
    ))
}

/// The query of `handle_lookup`, `key_log_head` and `key_log_account`. Its
/// parameter is documented on each operation.
#[derive(Deserialize)]
pub struct HeadQuery {
    pub(super) from: Option<u64>,
}

/// The query of `key_log_leaves`, documented there.
#[derive(Deserialize)]
pub struct LeavesQuery {
    start: u64,
    count: Option<u64>,
}

pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(key_log_head))
        .routes(routes!(key_log_leaves))
        .routes(routes!(key_log_account))
}
