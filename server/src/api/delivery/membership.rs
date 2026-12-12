//! Recover a device's own delivery reference on its home cell
//! (docs/guidelines/cells.md C2, C7, C11; docs/guidelines/delivery.md D9, D15).

use axum::Json;
use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use serde::Serialize;
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use super::groups::TAG;
use crate::address::{Address, GroupId};
use crate::api::delivery::no_store;
use crate::api::problem::{PROBLEM_JSON, Problem};
use crate::auth::extract::Device;
use crate::error::{ApiError, ApiResult};
use crate::refusal;
use crate::state::AppState;

#[derive(Serialize, ToSchema)]
struct SelfReference {
    /// The opaque routing reference of the caller's group leaf.
    member_ref: String,
}

/// Read a device's own group routing reference
///
/// A device asks its own cell, even if the group is homed elsewhere. The
/// cell answers only from its own mailbox mappings; it neither forwards
/// the request nor returns another device's reference. Every answer,
/// refusals included, is `Cache-Control: no-store`.
#[utoipa::path(
    get, path = "/v1/groups/{group_id}/self-reference", tag = TAG,
    operation_id = "group_self_reference",
    params(("group_id" = String, Path, description = "The delivery group.")),
    responses(
        (status = 200, description = "The device's sole routing reference.", body = SelfReference),
        (status = 403, description = "Agents may not read routing references.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 404, description = "No sole routing reference for this device and group, or the stored one is not a canonical reference on this cell.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 2, "status": "implied", "source": "ARCHITECTURE.md §5, §7"}))),
)]
async fn group_self_reference(
    State(app): State<AppState>,
    caller: Device,
    path: Result<Path<String>, PathRejection>,
) -> ApiResult<Json<SelfReference>> {
    caller.person()?;
    let not_found = ApiError::NotFound(refusal::GROUP);
    let Path(group_id) = path.map_err(|_| not_found)?;
    let group: GroupId = group_id.parse().map_err(|_| not_found)?;
    let local_group = group.is_local(&app.config);
    let member_ref = app
        .store
        .self_reference(
            group,
            caller.device_id.to_string(),
            caller.mailbox_id,
            local_group,
            app.clock.unix(),
        )
        .await?
        .ok_or(not_found)?;
    // Only a reference the device's upgrade can use: 32 canonical bytes at
    // this cell. A legacy row of any other shape is no reference (D9).
    let usable = member_ref
        .parse::<Address>()
        .is_ok_and(|address| address.is_reference() && address.is_local(&app.config));
    if !usable {
        return Err(not_found);
    }
    Ok(Json(SelfReference { member_ref }))
}

pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(group_self_reference))
        .layer(axum::middleware::map_response(no_store))
}
