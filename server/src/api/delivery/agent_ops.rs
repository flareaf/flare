//! What a sponsor's device does with its agents (docs/guidelines/agents.md
//! A3, A4; ARCHITECTURE.md §6): list them, renew one's credential for up
//! to 30 days, and revoke one at once. Only a person's device may.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use super::agents::TAG;
use crate::api::problem::{PROBLEM_JSON, Problem};
use crate::auth::extract::Device;
use crate::error::ApiResult;
use crate::service;
use crate::state::AppState;

/// The public part of an agent credential.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct AgentCredential {
    /// Base64url. `kind = agent`, the agent's public key, its sponsor, and
    /// the expiry, signed by the sponsor's identity key. Private labels,
    /// roles, conversation scope and AI disclosure belong to a separate
    /// card inside the group's encryption, not to this envelope.
    pub credential: String,
    /// RFC 3339, at most 30 days ahead. The server refuses the agent's
    /// token after it, whatever the agent's host does.
    pub expires_at: String,
    /// Base64url public MLS KeyPackages, with the credential envelope only.
    /// The signed private card must not appear in a KeyPackage.
    pub key_packages: Vec<String>,
}

/// An agent as the server knows it.
#[derive(Serialize, ToSchema)]
pub struct Agent {
    pub agent_id: String,
    /// RFC 3339.
    pub expires_at: String,
    /// RFC 3339, when revoked.
    pub revoked_at: Option<String>,
    /// RFC 3339. When its mailbox was last read. Told to the sponsor's
    /// devices only: it is how wireframes 5.7 and 10.7 know a host is
    /// offline (open question 24).
    pub last_seen_at: Option<String>,
    /// Messages per minute the server accepts from it.
    pub rate_per_minute: u32,
    /// Base64url. The agent's own Ed25519 key, which its credential
    /// certifies and its host proved: how a sponsor's device finds the
    /// agent it approved when the decision's answer was lost. Unique on
    /// the cell.
    pub agent_key: String,
}

/// List my agents
///
/// The sponsor's agents (wireframe 5.1). Names, hosts and chats are not
/// here: the app knows them from its own conversations with each agent.
#[utoipa::path(
    get,
    path = "/v1/agents",
    tag = TAG,
    operation_id = "agent_list",
    responses(
        (status = 200, description = "Active and ended agents of the account.", body = [Agent]),
        (status = 403, description = "An agent's signature cannot pair or manage agents.", body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 4, "status": "implied", "source": "ARCHITECTURE.md §6, §7"}))),
)]
pub async fn agent_list(
    State(app): State<AppState>,
    device: Device,
) -> ApiResult<Json<Vec<Agent>>> {
    device.person()?;
    Ok(Json(service::agents::list(&app, &device).await?))
}

/// Renew an agent
///
/// "Renew" (wireframes 5.7, 10.7): a credential re-signed for up to 30
/// days from now. Only a person's device can make one; an agent cannot
/// renew itself. A renewal only moves the end later: one that ends no
/// later than the current credential is refused, so a stale device or a
/// retried older renewal never shortens it; the current credential sent
/// again only adds its key packages.
#[utoipa::path(
    put,
    path = "/v1/agents/{agent_id}/credential",
    tag = TAG,
    operation_id = "agent_renew",
    params(("agent_id" = String, Path, description = "The agent.")),
    request_body = AgentCredential,
    responses(
        (status = 200, description = "Renewed.", body = Agent),
        (status = 403, description = "An agent's signature cannot pair or manage agents.", body = Problem, content_type = PROBLEM_JSON),
        (status = 404, description = "No agent of the caller's account has this id, or it is revoked.", body = Problem, content_type = PROBLEM_JSON),
        (status = 409, description = "The agent would keep more than 500 key packages (`key_packages_kept`); none of these was stored. Or the credential ends no later than the agent's current one (`renewal_outdated`): read `GET /v1/agents` for the end that holds.", body = Problem, content_type = PROBLEM_JSON),
        (status = 413, description = "A key package is over 16 KiB.", body = Problem, content_type = PROBLEM_JSON),
        (status = 422, description = "The credential is not an agent's, is not signed by the sponsor, ends more than 30 days ahead, differs from `expires_at`, or is for another key than the agent's; or a key package is empty, not base64url, or one of more than 100.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 4, "status": "decided", "source": "ARCHITECTURE.md §6 (ThreeSix A3-A5)"}))),
)]
pub async fn agent_renew(
    State(app): State<AppState>,
    device: Device,
    Path(agent_id): Path<String>,
    Json(body): Json<AgentCredential>,
) -> ApiResult<Json<Agent>> {
    device.person()?;
    Ok(Json(
        service::agents::renew(&app, &device, &agent_id, body).await?,
    ))
}

/// Revoke an agent
///
/// "Remove from everything" (wireframe 5.9). From this answer on the
/// server refuses the agent's own token and signature, even from a stolen
/// host. A group's delivery token, which any member can derive, ends with
/// the Remove commit the sponsor's device sends to every group the agent
/// is in; until then no other commit is accepted in those groups.
#[utoipa::path(
    delete,
    path = "/v1/agents/{agent_id}",
    tag = TAG,
    operation_id = "agent_revoke",
    params(("agent_id" = String, Path, description = "The agent.")),
    responses(
        (status = 204, description = "Revoked."),
        (status = 403, description = "An agent's signature cannot pair or manage agents.", body = Problem, content_type = PROBLEM_JSON),
        (status = 404, description = "No agent of the caller's account has this id.", body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 4, "status": "decided", "source": "ARCHITECTURE.md §6 (ThreeSix A6)"}))),
)]
pub async fn agent_revoke(
    State(app): State<AppState>,
    device: Device,
    Path(agent_id): Path<String>,
) -> ApiResult<StatusCode> {
    device.person()?;
    service::agents::revoke(&app, &device, &agent_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(agent_list))
        .routes(routes!(agent_renew))
        .routes(routes!(agent_revoke))
}
