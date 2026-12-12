//! Groups as the server sees them (ARCHITECTURE.md D1, §5, §7, §8): an
//! opaque id, the hash of a delivery token, an epoch counter and the
//! mailboxes to fan out to. It holds no name, member list or sender.

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use crate::api::problem::{PROBLEM_JSON, Problem};
use crate::api::wire::{MLS, Opaque};
use crate::auth::extract::{Device, GroupSender, GroupToken, TokenEpoch};
use crate::error::{ApiError, ApiResult};
use crate::ratelimit::{self, Class};
use crate::refusal;
use crate::service;
use crate::state::AppState;

pub const TAG: &str = "Groups and sending";

/// A delivery group to create.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct NewGroup {
    /// Base64url SHA-256 of the first delivery token. The token is 32
    /// bytes members export from the MLS group's secret for the epoch
    /// (label `flare delivery token`, empty context), so every commit
    /// changes it and a removed member cannot follow. It is sent as
    /// `Authorization: Bearer <base64url of the 32 bytes>`, and the hash is
    /// of the 32 bytes, not of the text.
    pub delivery_token_hash: String,
    /// The handle the creator's mailbox is known by in this group, as a
    /// reference on this cell: `<base64url SHA-256>@<cell>`. The creator
    /// makes it from 32 random bytes; it is not a key package's reference,
    /// and one that is gets 422.
    pub member_ref: String,
}

/// A delivery group.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct Group {
    /// Opaque random id with its home cell: `local@host`. The home is the
    /// cell the group was created on, which orders its commits (D14).
    pub group_id: String,
    /// The MLS epoch the server will accept the next commit for.
    pub epoch: u64,
}

/// An MLS commit and what the server must do with it.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct Commit {
    /// The epoch this commit ends. The server accepts exactly one commit
    /// per epoch, because MLS needs one party to order commits.
    pub epoch: u64,
    /// Base64url MLS commit message, fanned out to the group.
    pub commit: String,
    /// The Welcomes for the devices and agents this commit adds. MLS makes
    /// one Welcome for all of them, and it is carried once, with the
    /// references it is for. A commit names 100 references at most.
    pub welcomes: Vec<Welcome>,
    /// The references of the devices or agents this commit removes, as the
    /// group knows its members: the references their welcomes named, and
    /// the creator's handle. Each must be a member, or the commit is
    /// refused. Their mailboxes stop receiving the group. Welcomed and
    /// removed references count against the same 100.
    pub removed: Vec<String>,
    /// Base64url SHA-256 of the delivery token for the next epoch.
    pub next_delivery_token_hash: String,
}

/// One MLS Welcome and the devices and agents it is for.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct Welcome {
    /// References of the key packages that were claimed for the devices
    /// and agents this Welcome adds: one at least, and none twice in a
    /// commit. The server resolves each to a mailbox and queues the
    /// Welcome there, once for a device named twice. If a reference
    /// belongs to an agent, the agent's delivery token becomes valid for
    /// this group. A reference serves one welcome: a claim hands a package
    /// out once, and a last-resort package once per claim. A cell keeps
    /// the reference of a claimed key package for 30 days.
    pub key_package_refs: Vec<String>,
    /// Base64url MLS Welcome, carried once for all of them.
    pub welcome: String,
}

/// Create a delivery group
///
/// Opens a fan-out for a new conversation: one-to-one chats and groups are
/// the same thing here. The creator then commits the other members in.
#[utoipa::path(
    post,
    path = "/v1/groups",
    tag = TAG,
    operation_id = "group_create",
    request_body = NewGroup,
    responses(
        (status = 201, description = "The group can take commits and messages.", body = Group),
        (status = 403, description = "Agents may not create groups.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 422, description = "The token hash is not 32 bytes of base64url, or `member_ref` is not a reference on this cell or is a key package's.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 429, description = "The device's rate, or the account's for groups: 20 at once, then 60 an hour.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 2, "status": "implied", "source": "ARCHITECTURE.md §5, §8"}))),
)]
pub async fn group_create(
    State(app): State<AppState>,
    auth: Device,
    Json(body): Json<NewGroup>,
) -> ApiResult<(StatusCode, Json<Group>)> {
    let group = service::groups::create(&app, &auth, body).await?;
    Ok((StatusCode::CREATED, Json(group)))
}

/// Create a delivery group with a retry key
///
/// The creating device chooses a fresh random key and reuses it with the
/// same body if it does not get the answer. The answer is kept while the
/// group exists. A replay returns the original epoch, not the current one.
#[utoipa::path(
    put,
    path = "/v1/groups/creation/{key}",
    tag = TAG,
    operation_id = "group_create_once",
    params(("key" = String, Path, description = "32 random bytes as unpadded base64url")),
    request_body = NewGroup,
    responses(
        (status = 201, description = "The group was created.", body = Group),
        (status = 200, description = "The original creation answer.", body = Group),
        (status = 403, description = "Agents may not create groups.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 409, description = "This device already used the key for a different body.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 422, description = "Malformed creation key, delivery token hash or member reference.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 429, description = "The device's rate or the account's group creation rate.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 2, "status": "implied", "source": "ARCHITECTURE.md §5, §8"}))),
)]
pub async fn group_create_once(
    State(app): State<AppState>,
    auth: Device,
    Path(key): Path<String>,
    Json(body): Json<NewGroup>,
) -> ApiResult<(StatusCode, Json<Group>)> {
    let (group, first) = service::groups::create_once(&app, auth, &key, body).await?;
    let status = if first {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(group)))
}

/// Send a commit
///
/// Adds or removes members, devices and agents, or updates keys. Every
/// change the wireframes show as "everyone sees it" is one of these: adding
/// a person (4.2), adding an agent (4.6), removing a device (6.6), revoking
/// an agent (5.9). The server orders commits and learns which mailboxes
/// joined or left, never who they are or why. The body is 2 MiB at most;
/// the commit and each Welcome are at most 1 MiB, larger than a message
/// may be, because a post-quantum key package makes them large; a commit
/// adds 100 devices and agents at most, and a group has 1000 members at
/// most. Commits are limited per group: 20 at once, then 120 an hour, and
/// a group's commits and sends share a budget of 16 MiB at once, then
/// 32 MiB an hour.
///
/// A retry of the same commit under the same `Idempotency-Key` is answered
/// as the first was, with the token it was sent with, until the next commit
/// ends that token, and for 30 days at most. A retry counts against the
/// rate. Use a fresh random key for every commit: another commit under a
/// key already used is not a retry, and is ordered like any other.
#[utoipa::path(
    post,
    path = "/v1/groups/{group_id}/commits",
    tag = TAG,
    operation_id = "group_commit",
    params(
        ("group_id" = String, Path, description = "The delivery group."),
        ("Idempotency-Key" = String, Header, description = "1 to 128 visible ASCII characters, fresh and random for each commit. A retry of the same commit with the same key is answered as the first was."),
    ),
    request_body = Commit,
    responses(
        (status = 200, description = "Accepted and fanned out. The group is at the next epoch.", body = Group),
        (status = 409, description = "Another commit already ended this epoch: fetch it from the mailbox and try again. Or, with the detail `remove the revoked agent`, the group still holds an agent its sponsor revoked, and a commit must remove it first.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 404, description = "The group's home is not a cell of this server.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 413, description = "The commit or a welcome is over 1 MiB, or the body over 2 MiB.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 422, description = "A value is not base64url, the next token hash is not 32 bytes, the Idempotency-Key is missing or not 1 to 128 visible ASCII characters, `epoch` is not the group's with the current token, a welcome names no key package reference, a reference is named twice or there are more than 100 welcomed and removed, a welcomed reference on this cell is not one it holds for a device it still has (a claimed one is kept 30 days), was used by a welcome before, or is already a member, a removed reference is no member, the group would have more than 1000 members, or a reference names a cell that is not of this server.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 429, description = "Over the group's rate for commits, 20 at once and 120 an hour, or over its byte budget, which its sends and commits share: 16 MiB at once, then 32 MiB an hour. A token one epoch old has a rate of its own.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deliveryToken" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 2, "status": "decided", "source": "ARCHITECTURE.md D1, §8"}))),
)]
pub async fn group_commit(
    State(app): State<AppState>,
    auth: GroupToken,
    headers: HeaderMap,
    Json(body): Json<Commit>,
) -> ApiResult<Response> {
    let key = service::groups::idempotency_key(&headers)?;
    let (status, body) = service::groups::commit(&app, auth, key, body).await?;
    // The answer as it was stored: a retry is given the same bytes.
    let status = StatusCode::from_u16(status).map_err(|_| ApiError::Internal("stored status"))?;
    let json = [(header::CONTENT_TYPE, "application/json")];
    Ok((status, json, body).into_response())
}

/// Send a message
///
/// One MLS message, fanned out to every mailbox in the group. A person's
/// device proves only that it holds the group's delivery token, so the
/// server learns that the group got a message and not who sent it (§5).
/// An agent sends with its own token instead, which the server accepts
/// only for groups a commit added the agent to, at the agent's rate (§6).
#[utoipa::path(
    post,
    path = "/v1/groups/{group_id}/messages",
    tag = TAG,
    operation_id = "message_send",
    params(
        ("group_id" = String, Path, description = "The delivery group."),
        ("Idempotency-Key" = String, Header, description = "A retry with the same key within a day is delivered once."),
    ),
    request_body(content = Opaque, content_type = MLS, description = "An MLS application message or proposal."),
    responses(
        (status = 202, description = "Queued for every mailbox of the group on this cell, in one transaction with their sequence numbers. Mailboxes on other cells get it by hand-off."),
        (status = 409, description = "The token is the previous epoch's: a commit moved the group on, and no send under this Idempotency-Key was delivered. Read the mailbox and send again.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 403, description = "An agent's token is revoked, expired or not valid for this group.", body = Problem, content_type = PROBLEM_JSON),
        (status = 404, description = "The group's home is not a cell of this server.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 413, description = "Larger than a message may be. Send files as blobs.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 422, description = "The body is empty, or the Idempotency-Key is missing or not 1 to 128 visible ASCII characters.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 429, description = "Over the group's rate: 120 at once, then 7200 an hour, or for an agent's token over the agent's own rate; or over the group's byte budget, which its sends and commits share: 16 MiB at once, then 32 MiB an hour, of which sends leave 2 MiB for a commit. A send retried under the same key is charged again.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deliveryToken" = []), ("agentToken" = [])),
    extensions(("x-flare" = json!({"transport": "https-mls", "ring": 2, "status": "decided", "source": "ARCHITECTURE.md §5, §6"}))),
)]
pub async fn message_send(
    State(app): State<AppState>,
    sender: GroupSender,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<StatusCode> {
    let group_id = match sender {
        GroupSender::Member { group_id, epoch } => {
            // The sender catches up and sends again, unless this key was
            // delivered before the commit: then its first answer was lost,
            // and a send under a new key would deliver it twice.
            if epoch == TokenEpoch::Previous {
                let key = service::groups::idempotency_key(&headers);
                let scope = format!("{}{group_id}", service::fanout::SEND_SCOPE);
                let kept = match key {
                    Ok(key) => app.store.idempotency_get(scope, key).await?,
                    Err(_) => None,
                };
                return match kept {
                    Some(_) => Ok(StatusCode::ACCEPTED),
                    None => Err(ApiError::Conflict(refusal::GROUP_MOVED_ON)),
                };
            }
            // By group: the token names no sender to count by. Before the
            // body is read, so the limit bounds the reading too.
            app.limiter
                .check(Class::GroupSend, &group_id.to_string(), app.clock.now())?;
            group_id
        }
        // Its own rate was charged when its token was proved.
        GroupSender::Agent {
            group_id: Some(group_id),
            ..
        } => group_id,
        GroupSender::Agent { group_id: None, .. } => {
            return Err(ApiError::Unauthorized(refusal::AGENT_TOKEN));
        }
    };
    let key = service::groups::idempotency_key(&headers)?;
    let group = group_id.to_string();
    // Read here and not by an extractor, so the read stops at the size a
    // message may be.
    let limit = app.config.max_message_bytes;
    let read = axum::body::to_bytes(body, limit).await;
    let bytes = read.map_err(|_| ApiError::TooLarge(refusal::MESSAGE_TOO_LARGE))?;
    if bytes.is_empty() {
        return Err(ApiError::Unprocessable(refusal::EMPTY_MESSAGE));
    }
    // Once its size is known: the byte budget sends and commits share.
    // Sends leave what one commit's body may be, so a member that floods
    // cannot keep the others from changing who is in the group.
    let cost = ratelimit::kib(bytes.len());
    let reserve = ratelimit::kib(crate::MAX_BODY);
    app.limiter
        .check_cost_leaving(Class::GroupBytes, &group, cost, reserve, app.clock.now())?;
    service::fanout::send(&app, group_id, key, bytes).await?;
    Ok(StatusCode::ACCEPTED)
}

pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(group_create))
        .routes(routes!(group_create_once))
        .routes(routes!(group_commit))
        .routes(routes!(message_send))
}
