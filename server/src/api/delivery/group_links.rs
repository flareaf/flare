//! Group invite links (wireframes 11.3-11.5, open question 27; checked
//! against ARCHITECTURE.md D4, §4, §7). Proposed: D4 decides invites to a
//! person only. The server holds a card it cannot open and relays a
//! request to join; an admin's commit does the adding.

#![allow(clippy::disallowed_types)]

use serde::Serialize;
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use crate::api::problem::{NotBuilt, PROBLEM_JSON, Problem};
use crate::state::AppState;

pub const TAG: &str = "Group links";

/// A group's link, as stored.
#[derive(Serialize, ToSchema)]
pub struct GroupLink {
    /// The public part of the link, before the `#`.
    pub selector: String,
    /// Base64url. The group's card (name, how many people, each agent
    /// with its sponsor, end date and AI, the disappearing timer: all of
    /// wireframe 11.4), encrypted with the key that sits after the `#` in
    /// the link, which no browser or app ever sends.
    pub sealed_card: String,
}

/// A request to join through a link.
#[derive(Serialize, ToSchema)]
pub struct JoinRequest {
    /// Base64url MLS external proposal to add the asker, with their name,
    /// photo and handle sealed to the group. Admins see wireframe 11.5;
    /// nothing the asker writes reaches the group, because there is
    /// nowhere to write it.
    pub proposal: String,
    /// Base64url KeyPackages, one per device, for the admin who adds them.
    pub key_packages: Vec<String>,
}

/// Set a group's link
///
/// Turns the link on or replaces its card when the group changes. "Reset
/// link" is this with a new selector.
#[utoipa::path(
    put,
    path = "/v1/groups/{group_id}/link",
    tag = TAG,
    operation_id = "group_link_set",
    params(("group_id" = String, Path, description = "The delivery group.")),
    request_body = GroupLink,
    responses((status = 204, description = "The link works.")),
    security(("deliveryToken" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 5, "status": "proposed", "source": "wireframes open question 27"}))),
)]
pub async fn group_link_set() -> NotBuilt {
    NotBuilt
}

/// Turn a group's link off
#[utoipa::path(
    delete,
    path = "/v1/groups/{group_id}/link",
    tag = TAG,
    operation_id = "group_link_remove",
    params(("group_id" = String, Path, description = "The delivery group.")),
    responses((status = 204, description = "The link is dead.")),
    security(("deliveryToken" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 5, "status": "proposed", "source": "wireframes open question 27"}))),
)]
pub async fn group_link_remove() -> NotBuilt {
    NotBuilt
}

/// Open a group link
///
/// The locked card behind a link, for the app to open with the key in the
/// link and draw wireframe 11.4.
#[utoipa::path(
    get,
    path = "/v1/group-links/{selector}",
    tag = TAG,
    operation_id = "group_link_open",
    params(("selector" = String, Path, description = "The link's public part.")),
    responses(
        (status = 200, description = "The locked card.", body = GroupLink),
        (status = 404, description = "Reset or turned off.", body = Problem, content_type = PROBLEM_JSON),
    ),
    security(()),
    extensions(("x-flare" = json!({"transport": "https", "ring": 5, "status": "proposed", "source": "wireframes open question 27"}))),
)]
pub async fn group_link_open() -> NotBuilt {
    NotBuilt
}

/// Ask to join a group
///
/// Fans a join request out to the group. An admin's device shows who is
/// asking before anything happens (wireframe 11.5), then commits the add
/// or lets the request lapse. With "Admins approve each person" switched
/// off (11.3), a device that may add members commits the add unasked.
#[utoipa::path(
    post,
    path = "/v1/group-links/{selector}/join-requests",
    tag = TAG,
    operation_id = "group_join_request",
    params(("selector" = String, Path, description = "The link's public part.")),
    request_body = JoinRequest,
    responses(
        (status = 202, description = "Queued, or silently dropped."),
        (status = 429, description = "Too many requests from this account for now.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 5, "status": "proposed", "source": "wireframes open question 27"}))),
)]
pub async fn group_join_request() -> NotBuilt {
    NotBuilt
}

pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(group_link_set, group_link_remove))
        .routes(routes!(group_link_open))
        .routes(routes!(group_join_request))
}
