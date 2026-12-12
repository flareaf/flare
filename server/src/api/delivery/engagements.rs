//! Engagement invites (docs/guidelines/keys.md K13; docs/guidelines/agents.md
//! A7, A8, A10; docs/guidelines/envelopes.md E7, E9): one seat in a room,
//! opened by a member's device and taken, fetched or declined by whoever
//! holds the link. The cell keeps the secret's hash, the room's delivery
//! id, an end, an optional recipient key and the sealed bundle it cannot
//! open. Every operation is behind the agents switch.
//!
//! The members' signed operations have no forwarding row: every member
//! that signs them, the sponsor's devices and agent, lives on the sponsor's
//! home cell, where the room was opened (agents.md A6). The bearer's are
//! forwarded by the token's host, as a contact token's claim is, and a
//! join states the joiner's device and account (docs/guidelines/cells.md
//! C7, C8).

use axum::Json;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use crate::api::delivery::groups::Group;
use crate::api::problem::{PROBLEM_JSON, Problem};
use crate::auth::extract::{Caller, Device, EngagementBearer};
use crate::cells::forward::Forwarded;
use crate::error::ApiResult;
use crate::service;
use crate::state::AppState;

mod cors;

pub const TAG: &str = "Engagements";

/// A seat to open in a room.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct NewEngagement {
    /// The room's delivery id. The signer's device must be a member.
    pub group_id: String,
    /// Base64url SHA-256 of the secret's text: the 43 characters of
    /// base64url the link carries after the `/` (K13).
    pub secret_hash: String,
    /// Base64url of the identity key that alone may take the seat, or
    /// absent for whoever holds the link.
    pub recipient: Option<String>,
    /// RFC 3339: when the invite ends, at most 30 days ahead.
    pub expires_at: String,
}

/// An opened seat.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct EngagementCreated {
    /// The selector the cell minted: its cell's number, then 15 base32
    /// digits. It stands before the `@` in the link's token, and the bundle
    /// is sealed to it (E9).
    pub selector: String,
}

/// A bundle sealed at an epoch.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct BundleUpdate {
    /// The room's MLS epoch the GroupInfo inside is of.
    pub epoch: u64,
    /// Base64url `nonce ‖ ciphertext ‖ tag`, at most 262,144 bytes.
    pub bundle: String,
}

/// The sealed bundle, for the link's holder.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct EngagementBundle {
    /// Base64url `nonce ‖ ciphertext ‖ tag`: open it with the link's key.
    pub bundle: String,
    /// The room's MLS epoch it was sealed at.
    pub epoch: u64,
    /// RFC 3339: when the invite ends.
    pub expires_at: String,
}

/// An external commit that takes the seat.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct JoinRequest {
    /// The room's epoch the commit ends: the bundle's.
    pub epoch: u64,
    /// Base64url MLS commit message, made from the bundle's GroupInfo and
    /// tree, with the link's 32 secret bytes as its authenticated data
    /// (K13). The cell does not read it; the members check the seat.
    pub commit: String,
    /// The handle the joiner's mailbox is known by in this room, as a
    /// reference on the joiner's own cell: `<base64url of 32 random
    /// bytes>@<cell>`, as `NewGroup.member_ref`.
    pub member_ref: String,
    /// Base64url SHA-256 of the delivery token of the epoch the commit
    /// begins.
    pub delivery_token_hash: String,
}

/// Open a seat
///
/// Registers an engagement invite for a room the signing person's device
/// is in. The bundle follows in `PUT /v1/engagements/{selector}/bundle`,
/// once it is sealed to the selector this answers. 20 at once per account,
/// then about 100 a day.
#[utoipa::path(
    post,
    path = "/v1/engagements",
    tag = TAG,
    operation_id = "engagement_create",
    request_body = NewEngagement,
    responses(
        (status = 201, description = "The seat is open.", body = EngagementCreated),
        (status = 403, description = "An agent's signature (`agents_may_not`), or a device that is not in the room (`not_a_member`).",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 422, description = "The group, the hash or the recipient is not one, or `expires_at` is not in the next 30 days.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 4, "status": "decided", "source": "docs/guidelines/keys.md K13"}))),
)]
pub async fn engagement_create(
    State(app): State<AppState>,
    device: Device,
    Json(body): Json<NewEngagement>,
) -> ApiResult<(StatusCode, Json<EngagementCreated>)> {
    let created = service::engagements::register(&app, &device, body).await?;
    Ok((StatusCode::CREATED, Json(created)))
}

/// Store the sealed bundle
///
/// From any member device of the room, a person's or the agent's: the one
/// that commits while the seat is open seals the bundle again at the new
/// epoch. The highest epoch stays; the same epoch again replaces it.
#[utoipa::path(
    put,
    path = "/v1/engagements/{selector}/bundle",
    tag = TAG,
    operation_id = "engagement_bundle_put",
    params(("selector" = String, Path, description = "The invite's selector.")),
    request_body = BundleUpdate,
    responses(
        (status = 204, description = "Stored."),
        (status = 403, description = "The signer is not in the room (`not_a_member`).",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 409, description = "The invite holds a bundle of a later epoch (`stale_epoch`).",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 410, description = "The invite was taken, declined, withdrawn or ended, or there is none (`engagement_gone`).",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 413, description = "Over 262,144 bytes (`bundle_too_large`).",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 4, "status": "decided", "source": "docs/guidelines/envelopes.md E9"}))),
)]
pub async fn engagement_bundle_put(
    State(app): State<AppState>,
    caller: Caller,
    Path(selector): Path<String>,
    Json(body): Json<BundleUpdate>,
) -> ApiResult<StatusCode> {
    service::engagements::replace_bundle(&app, &caller, selector, body).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Withdraw a seat
///
/// The link stops working: its holder is told the invite is gone. The
/// answer is the same when there is no such open invite.
#[utoipa::path(
    delete,
    path = "/v1/engagements/{selector}",
    tag = TAG,
    operation_id = "engagement_withdraw",
    params(("selector" = String, Path, description = "The invite's selector.")),
    responses(
        (status = 204, description = "The seat is closed."),
        (status = 403, description = "An agent's signature (`agents_may_not`), or a device that is not in the room (`not_a_member`).",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 4, "status": "decided", "source": "docs/guidelines/agents.md A10"}))),
)]
pub async fn engagement_withdraw(
    State(app): State<AppState>,
    caller: Caller,
    Path(selector): Path<String>,
) -> ApiResult<StatusCode> {
    service::engagements::withdraw(&app, &caller, selector).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Fetch the sealed bundle
///
/// For the link's holder, from the app or the site's page: a page on
/// `flareaf.com` may call it (CORS). 30 at once per invite, then 1,800 an
/// hour.
#[utoipa::path(
    get,
    path = "/v1/engagements/{selector}",
    tag = TAG,
    operation_id = "engagement_fetch",
    params(("selector" = String, Path, description = "The invite's selector, as in the token.")),
    responses(
        (status = 200, description = "The bundle at the room's newest epoch a member stored.", body = EngagementBundle),
        (status = 410, description = "The invite was taken, declined, withdrawn or ended (`engagement_gone`): which, the answer does not say.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("engagementToken" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 4, "status": "decided", "source": "docs/guidelines/envelopes.md E7"}))),
)]
pub async fn engagement_fetch(
    State(app): State<AppState>,
    bearer: EngagementBearer,
) -> ApiResult<Json<EngagementBundle>> {
    Ok(Json(service::engagements::fetch(&app, &bearer).await?))
}

/// Decline the seat
///
/// Closes the invite and puts a `seat` item, `{"selector", "state":
/// "declined"}`, in every mailbox of the room, so the sponsor and the
/// agent learn of it. A page on `flareaf.com` may call it (CORS).
#[utoipa::path(
    post,
    path = "/v1/engagements/{selector}/decline",
    tag = TAG,
    operation_id = "engagement_decline",
    params(("selector" = String, Path, description = "The invite's selector, as in the token.")),
    responses(
        (status = 204, description = "Declined."),
        (status = 410, description = "The invite was taken, declined, withdrawn or ended (`engagement_gone`).",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("engagementToken" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 4, "status": "decided", "source": "docs/guidelines/keys.md K13"}))),
)]
pub async fn engagement_decline(
    State(app): State<AppState>,
    bearer: EngagementBearer,
) -> ApiResult<StatusCode> {
    service::engagements::decline(&app, bearer).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Take the seat
///
/// Appends one external commit to the room at its current epoch, makes the
/// signing device a member and closes the invite, in one transaction. Sent
/// with the link's token and signed by a person's device: through the
/// joiner's own cell, which states the device and its account to the
/// room's home. The answer is a commit's.
#[utoipa::path(
    post,
    path = "/v1/engagements/{selector}/join",
    tag = TAG,
    operation_id = "engagement_join",
    params(("selector" = String, Path, description = "The invite's selector, as in the token.")),
    request_body = JoinRequest,
    responses(
        (status = 201, description = "The device is a member; the room is at the next epoch.", body = Group),
        (status = 403, description = "An agent's signature (`agents_may_not`), or the seat is for another account (`not_recipient`).",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 409, description = "The room is at another epoch (`stale_epoch`): fetch the bundle again and build a new commit. The seat stays open.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 410, description = "The invite was taken, declined, withdrawn or ended (`engagement_gone`).",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 413, description = "The commit is larger than a commit may be.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 422, description = "The commit, the hash or the reference is not one, or the reference is taken.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("engagementToken" = [], "deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 4, "status": "decided", "source": "docs/guidelines/keys.md K13"}))),
)]
pub async fn engagement_join(
    State(app): State<AppState>,
    device: Device,
    forwarded: Option<Extension<Forwarded>>,
    bearer: EngagementBearer,
    Json(body): Json<JoinRequest>,
) -> ApiResult<(StatusCode, Json<Group>)> {
    let by = forwarded.map(|Extension(by)| by);
    let joined = service::engagements::join(&app, &device, by, bearer, body).await?;
    Ok((StatusCode::CREATED, Json(joined)))
}

pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(engagement_create))
        .routes(routes!(engagement_bundle_put))
        .routes(routes!(engagement_fetch, engagement_withdraw))
        .routes(routes!(engagement_decline))
        .routes(routes!(engagement_join))
        .layer(axum::middleware::from_fn(cors::layer))
}
