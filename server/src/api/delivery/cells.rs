//! Between cells (ARCHITECTURE.md D9, D13, D14, §7, §9; ring 8): how one
//! cell of a server reaches another. A cell forwards a client's request to
//! the home of what it names, and hands ciphertext to the cell that holds a
//! mailbox. A server with one cell uses none of it.

use std::collections::HashSet;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use crate::api::delivery::mailbox::ItemKind;
use crate::api::problem::{PROBLEM_JSON, Problem};
use crate::auth::extract::PeerCell;
use crate::auth::tokens::unb64;
use crate::cells::directory::{find_home, record_home};
use crate::cells::handoff::receive;
use crate::cells::pairing::decided;
use crate::error::{ApiError, ApiResult};
use crate::ratelimit::Class;
use crate::refusal;
use crate::service::groups::idempotency_key;
use crate::state::AppState;
use crate::store::groups::MAX_MEMBERS;

pub mod describe;
pub mod nonces;

pub const TAG: &str = "Between cells";

/// From a group's home, ciphertext for mailboxes on the receiving cell: an
/// item names its bytes once and every mailbox they are for. From either
/// side, a notice about members of the other's group.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct Handoff {
    /// The group it came through, with its home: `local@host`.
    pub group_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<HandoffItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<HandoffNotice>,
}

/// One item for one or more mailboxes.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct HandoffItem {
    /// The key-package references the mailboxes are known by in this group.
    pub member_refs: Vec<String>,
    pub kind: ItemKind,
    /// Base64url ciphertext.
    pub ciphertext: String,
}

/// What a member's cell tells a group's home, or the home a member's cell,
/// about members of the group.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct HandoffNotice {
    pub kind: NoticeKind,
    /// The key-package references of the members it is about.
    pub member_refs: Vec<String>,
}

/// `agent_revoked`: the agent these references stand for was revoked on
/// its cell. `left`: from a member's cell, its device was removed; from the
/// home, a commit removed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum NoticeKind {
    AgentRevoked,
    Left,
}

/// What the receiving cell answers a hand-off with.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct HandoffReceipt {
    /// For each reference a welcome of this hand-off reached, the device it
    /// stands for, so the home can check that device's reads.
    #[serde(default)]
    pub members: Vec<HandedMember>,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct HandedMember {
    pub member_ref: String,
    /// The device's address.
    pub device_id: String,
}

/// Where an account lives.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct Home {
    /// The cell that holds the account's mailboxes and key packages.
    pub home: String,
}

/// A decision of a pairing on the receiving cell, from the cell its
/// sponsor lives on.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct PairingVerdict {
    /// The sponsor's device that decided: an address homed on the cell
    /// that signs, the one that answered the pairing.
    pub device_id: String,
    pub approve: bool,
    /// When approving: the agent's id, an address homed on the cell that
    /// signs.
    pub agent_id: Option<String>,
    /// When approving: base64url, the key the sponsor's credential is for.
    pub agent_key: Option<String>,
    /// When approving: base64url, see `Pairing.reply`.
    pub reply: Option<String>,
}

/// What the pairing's cell made of an approval. The token itself stays
/// there, for the host to read once.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct PairingMinted {
    /// The selector of the token the pairing's cell minted.
    pub token_selector: String,
    /// Base64url SHA-256 of the whole token.
    pub token_hash: String,
    /// Base64url: the key the host proved.
    pub agent_key: String,
}

/// Hand off ciphertext
///
/// A group's home cell gives another cell the items for its mailboxes, and
/// either side tells the other about members of the other's group. The
/// receiving cell queues the items in one transaction, as it would a local
/// send. The sending cell retries until this answers, and the idempotency
/// key makes a retry deliver once.
#[utoipa::path(
    post,
    path = "/v1/cells/handoffs",
    tag = TAG,
    operation_id = "cell_handoff",
    params(("Idempotency-Key" = String, Header, description = "A retry with the same key is delivered once.")),
    request_body = Handoff,
    responses(
        (status = 202, description = "Queued for every mailbox named.", body = HandoffReceipt),
        (status = 403, description = "The signature is not from a cell of this server, or the group is not one the signer may hand off for.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 422, description = "The Idempotency-Key header is missing, an item or a notice names no mailbox, or an item is a request; or the hand-off has more than one item, an item or a notice names more than 1000 references or one twice, or a reference is over 300 bytes.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 429, description = "The cell posted more hand-offs than its rate allows.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("cellSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 8, "status": "implied", "source": "ARCHITECTURE.md D14, §9"}))),
)]
pub async fn cell_handoff(
    State(app): State<AppState>,
    peer: PeerCell,
    headers: HeaderMap,
    Json(body): Json<Handoff>,
) -> ApiResult<(StatusCode, Json<HandoffReceipt>)> {
    app.limiter
        .check(Class::PeerHandoff, &peer.host, app.clock.now())?;
    let key = idempotency_key(&headers)?;
    let named = ApiError::Unprocessable(refusal::HANDOFF_WITHOUT_REFERENCE);
    let items = &body.items;
    let notice = body.notice.as_ref().map(|notice| &notice.member_refs);
    if items.is_empty() == notice.is_none()
        || items.iter().any(|item| item.member_refs.is_empty())
        || notice.is_some_and(Vec::is_empty)
    {
        return Err(named);
    }
    // Requests are no group's.
    if items.iter().any(|item| item.kind == ItemKind::Request) {
        return Err(ApiError::Unprocessable(refusal::HANDOFF_ITEM_KIND));
    }
    // What an outbox row carries, and no more: the work of one hand-off is
    // bounded as a commit's is.
    let lists = items.iter().map(|item| &item.member_refs).chain(notice);
    if items.len() > 1 || !lists.into_iter().all(|refs| bounded(refs)) {
        return Err(ApiError::Unprocessable(refusal::HANDOFF_BEYOND_BOUNDS));
    }
    let receipt = receive(&app, &peer, key, body).await?;
    Ok((StatusCode::ACCEPTED, Json(receipt)))
}

/// Decide a pairing from the sponsor's cell
///
/// A pairing is on the cell its host opened it on, and the agent it makes
/// lives on its sponsor's cell. When the two differ, the sponsor's cell
/// tells the pairing's cell the decision. The pairing's cell checks the
/// pairing, mints the delivery token for the host to read once, and
/// answers with the token's hash. The token itself never leaves it.
#[utoipa::path(
    put,
    path = "/v1/cells/pairings/{pairing_id}/decision",
    tag = TAG,
    operation_id = "cell_pairing_decide",
    params(("pairing_id" = String, Path, description = "The pairing.")),
    request_body = PairingVerdict,
    responses(
        (status = 200, description = "Approved: the token's selector and hash.", body = PairingMinted),
        (status = 204, description = "Refused."),
        (status = 403, description = "The signature is not from a cell of this server, or the device or the agent is not homed on the cell that signed.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 404, description = "No such pairing on this cell.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 409, description = "The pairing is not waiting for a decision, or another device answered it.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 410, description = "The window ended.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 422, description = "A value is missing or not base64url, or the key is not the one the host proved.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("cellSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 8, "status": "implied", "source": "ARCHITECTURE.md §6, §9"}))),
)]
pub async fn cell_pairing_decide(
    State(app): State<AppState>,
    peer: PeerCell,
    Path(pairing_id): Path<String>,
    Json(body): Json<PairingVerdict>,
) -> ApiResult<Response> {
    Ok(match decided(&app, &peer, &pairing_id, body).await? {
        Some(minted) => Json(minted).into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    })
}

/// Find an account's home
///
/// Asked of the directory cell by another cell that has an identity key
/// and needs to know where to forward. Clients never call it: they ask
/// their own cell, and a handle lookup already answers with the home.
#[utoipa::path(
    get,
    path = "/v1/cells/homes/{identity_key}",
    tag = TAG,
    operation_id = "cell_home",
    params(("identity_key" = String, Path, description = "Base64url identity key.")),
    responses(
        (status = 200, description = "The account's home cell.", body = Home),
        (status = 403, description = "The signature is not from a cell of this server, or this cell is not the directory.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 404, description = "No account on this server has that key.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 422, description = "The key is not 32 bytes of base64url.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("cellSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 8, "status": "implied", "source": "ARCHITECTURE.md §9"}))),
)]
pub async fn cell_home(
    State(app): State<AppState>,
    _peer: PeerCell,
    Path(identity_key): Path<String>,
) -> ApiResult<Json<Home>> {
    let identity_key = key(&identity_key)?;
    let home = find_home(&app, identity_key).await?;
    Ok(Json(Home { home }))
}

/// Record an account's home
///
/// Told to the directory cell by the cell an account was created on. The
/// directory cell records the home and appends the identity key to the
/// server's key log, so the log has one writer.
#[utoipa::path(
    put,
    path = "/v1/cells/homes/{identity_key}",
    tag = TAG,
    operation_id = "cell_home_set",
    params(("identity_key" = String, Path, description = "Base64url identity key.")),
    request_body = Home,
    responses(
        (status = 204, description = "Recorded."),
        (status = 403, description = "The signature is not from a cell of this server, the home is not the signer, or this cell is not the directory.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 409, description = "The key already has a home on another cell.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 422, description = "The key is not 32 bytes of base64url.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 429, description = "The cell posted more hand-offs and homes than its rate allows.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("cellSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 8, "status": "implied", "source": "ARCHITECTURE.md §9"}))),
)]
pub async fn cell_home_set(
    State(app): State<AppState>,
    peer: PeerCell,
    Path(identity_key): Path<String>,
    Json(body): Json<Home>,
) -> ApiResult<StatusCode> {
    app.limiter
        .check(Class::PeerHandoff, &peer.host, app.clock.now())?;
    let identity_key = key(&identity_key)?;
    // A cell speaks for its own accounts only (C6).
    if body.home != peer.host {
        return Err(ApiError::Forbidden(refusal::HOME_NOT_SIGNER));
    }
    record_home(&app, identity_key, body.home).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The most bytes one reference a hand-off names may have.
const MAX_REF_BYTES: usize = 300;

/// Whether a hand-off's list of references is one a commit could have
/// made: at most a group's members, none twice, none too long.
fn bounded(refs: &[String]) -> bool {
    let most = usize::try_from(MAX_MEMBERS).unwrap_or(usize::MAX);
    let mut seen = HashSet::with_capacity(refs.len());
    refs.len() <= most
        && refs
            .iter()
            .all(|reference| reference.len() <= MAX_REF_BYTES && seen.insert(reference))
}

/// An identity key from a path: 32 bytes of base64url.
fn key(text: &str) -> ApiResult<[u8; 32]> {
    unb64(text)
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or(ApiError::Unprocessable(refusal::IDENTITY_KEY))
}

pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(describe::cell_describe))
        .routes(routes!(nonces::cell_nonces))
        .routes(routes!(cell_handoff))
        .routes(routes!(cell_pairing_decide))
        .routes(routes!(cell_home, cell_home_set))
}
