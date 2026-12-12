//! First contact (ARCHITECTURE.md D4, §7): no stranger can put text in
//! front of you. An invite carries a contact token; a handle only lets
//! someone send a request that has no room for a message.

use axum::Json;
use axum::body::{Body, to_bytes};
use axum::extract::{FromRequest, Path, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use crate::api::problem::{PROBLEM_JSON, Problem};
use crate::auth::extract::{Asker, Device};
use crate::error::{ApiError, ApiResult};
use crate::refusal;
use crate::service;
use crate::state::AppState;

use super::{Peer, network};

pub mod reach;

pub const TAG: &str = "First contact";

/// A contact token to register. The token itself stays on the device and
/// in the invite link; the server keeps a hash (ThreeSix A2).
#[derive(Serialize, Deserialize, ToSchema)]
pub struct NewContactToken {
    /// The public half: 1 to 64 characters of `A-Z a-z 0-9 _ -`, unique on
    /// the cell, so make it random. It names the token so it can be reset,
    /// and stands before the `@` when the token is sent.
    pub selector: String,
    /// Base64url SHA-256 of the secret half: of its bytes exactly as they
    /// will stand in the `Authorization` header.
    pub secret_hash: String,
    /// `once` for the token inside a request; `many` for an invite link or
    /// QR code.
    pub uses: TokenUses,
    /// RFC 3339. Open question 4 of the wireframes: how long an invite
    /// lives.
    pub expires_at: Option<String>,
}

/// How many times a contact token may be spent.
#[derive(Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TokenUses {
    Once,
    Many,
}

/// A request to connect, by handle.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct ConnectRequest {
    /// Who to ask, without the `@`.
    pub handle: String,
    /// Base64url of exactly 512 bytes. Sealed to the other account's identity
    /// key (HPKE): the asker's identity key, handle, and a `once` contact
    /// token for the answer. There is no text field, and the fixed length
    /// leaves no room to smuggle one.
    pub sealed: String,
}

/// Register a contact token
///
/// Makes the caller's key packages claimable by whoever holds the token:
/// the code and link of wireframe 3.1, or the one-time token sealed inside
/// a request.
#[utoipa::path(
    post,
    path = "/v1/contact-tokens",
    tag = TAG,
    operation_id = "contact_token_register",
    request_body = NewContactToken,
    responses(
        (status = 201, description = "The token can be spent."),
        (status = 403, description = "An agent's signature cannot manage contact tokens.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 409, description = "The selector is taken, by this account or another, or a contact grant reserved it: one it minted or retired stays unavailable even after its token is gone.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 422, description = "The selector is not in its shape, the hash is not 32 bytes, or `expires_at` is not a time still to come.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 2, "status": "decided", "source": "ARCHITECTURE.md D4"}))),
)]
pub async fn contact_token_register(
    State(app): State<AppState>,
    auth: Device,
    Json(body): Json<NewContactToken>,
) -> ApiResult<StatusCode> {
    service::keys::register(&app, &auth, body).await?;
    Ok(StatusCode::CREATED)
}

/// Reset a contact token
///
/// "Reset my code" (wireframe 3.1): old links and codes stop working.
/// People already connected are untouched, because a token only ever
/// fetched key packages. Resetting a contact grant's selector revokes its
/// slot at the next generation, for every device of the account.
#[utoipa::path(
    delete,
    path = "/v1/contact-tokens/{selector}",
    tag = TAG,
    operation_id = "contact_token_reset",
    params(("selector" = String, Path, description = "The token's public half.")),
    responses(
        (status = 204, description = "The token no longer works. The answer is the same when the account has no such token."),
        (status = 403, description = "An agent's signature cannot manage contact tokens.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 2, "status": "implied", "source": "ARCHITECTURE.md D4"}))),
)]
pub async fn contact_token_reset(
    State(app): State<AppState>,
    auth: Device,
    Path(selector): Path<String>,
) -> ApiResult<StatusCode> {
    service::keys::reset(&app, &auth, &selector).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Ask to connect
///
/// Puts a content-free request in the mailboxes of the account behind a
/// handle (wireframes 3.4, 3.5). Accepting is not a call to the server:
/// the other person's device spends the token inside the request, claims
/// the asker's key packages and starts the conversation. Ignoring sends
/// nothing, so the asker cannot tell ignored from unseen. Blocking is the
/// receiving devices dropping later requests from that key and revoking
/// their grant; the server keeps no block list (§7): a revoked grant does
/// not say whether it was a block or a removal. A mailbox keeps the newest 100 requests.
#[utoipa::path(
    post,
    path = "/v1/requests",
    tag = TAG,
    operation_id = "request_send",
    request_body = ConnectRequest,
    responses(
        (status = 202, description = "Queued, or silently dropped. The answer is the same either way."),
        (status = 403, description = "An agent's signature cannot ask to connect.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 422, description = "`sealed` is not the fixed size.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 429, description = "Too many requests from this account, or this network, for now: 20 at once from an account, then 20 an hour; 60 at once from a network, then 120 an hour.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 2, "status": "decided", "source": "ARCHITECTURE.md D4"}))),
)]
pub async fn request_send(
    State(app): State<AppState>,
    asker: Asker,
    peer: Peer,
    request: Request,
) -> Result<StatusCode, Response> {
    // Read here, not by an extractor: the service may forward the request
    // whole to the cell the handle's account lives on.
    let (parts, body) = request.into_parts();
    let limit = app.config.max_message_bytes;
    let too_large = |_| ApiError::TooLarge(refusal::BODY_TOO_LARGE).into_response();
    let bytes = to_bytes(body, limit).await.map_err(too_large)?;
    // Parsed as the `Json` extractor parses it, its refusals included.
    let mut copy = Request::new(Body::from(bytes.clone()));
    *copy.headers_mut() = parts.headers.clone();
    let parsed = Json::<ConnectRequest>::from_request(copy, &app).await;
    let Json(asked) = parsed.map_err(IntoResponse::into_response)?;
    let network = network(&app, &parts.headers, peer);
    let original = Request::from_parts(parts, Body::from(bytes));
    let sent = service::handles::request(&app, &asker, &network, asked, original);
    sent.await.map_err(IntoResponse::into_response)?;
    Ok(StatusCode::ACCEPTED)
}

pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(contact_token_register))
        .routes(routes!(contact_token_reset))
        .merge(reach::router())
        .routes(routes!(request_send))
}
