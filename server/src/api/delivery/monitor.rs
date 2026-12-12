//! Delivery service probes (docs/guidelines/observability.md O5;
//! ARCHITECTURE.md §5, §7).

use axum::Json;
use axum::extract::State;
use axum::http::HeaderMap;
use serde::Serialize;
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use crate::api::problem::{PROBLEM_JSON, Problem};
use crate::error::{ApiError, ApiResult};
use crate::obs::{self, Health};
use crate::state::AppState;

use super::{Peer, public_read};

pub const TAG: &str = "Monitor";

/// What the monitor probe answers.
#[derive(Serialize, ToSchema)]
pub struct Monitor {
    /// Always `ok`: what a cell that can take requests answers. A part
    /// without which it cannot is the 503, whose `detail` is its code.
    #[schema(example = "ok")]
    pub status: String,
    /// Parts of the cell that fail while the rest serves, from a closed
    /// list, left out when none does (docs/guidelines/observability.md O5).
    /// `blobs`: the backend failed its 2-second probe or local free space
    /// is below FLARE_BLOB_MIN_FREE_BYTES. Files cannot be uploaded safely.
    /// `outbox`: a cell of the server has not taken what this cell holds
    /// for it for more than 10 minutes. Messages for its members wait;
    /// nothing is lost before the mailbox's time.
    /// `push`: APNs or FCM failed its last wake for a fault of the cell's
    /// own: no answer, a 5xx, a 429 or its credentials refused. Wakes are
    /// still sent; the flag clears at the next one taken.
    /// `turn`: the relay provider's last answer to a mint was an error, no
    /// answer within 10 seconds, or no usable entry. Calls are not relayed
    /// until a mint succeeds.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub degraded: Vec<String>,
}

/// Monitor probe
///
/// Answers whether the service can take requests. It needs no credentials
/// and reveals nothing about any account, device or mailbox. Each call
/// reads the database, so it is limited by network like a lookup.
#[utoipa::path(
    get,
    path = "/v1/monitor",
    tag = TAG,
    operation_id = "monitor",
    responses(
        (status = 200, description = "The service can take requests. `degraded`, when present, names the parts that fail.", body = Monitor),
        (status = 429, description = "Too many lookups, heads and probes from this network for now: 600 at once, then 36000 an hour.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 503, description = "The service cannot take requests. `detail` is the code of the part that fails: `storage`.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(()),
    extensions(("x-flare" = json!({"transport": "https", "ring": 2, "status": "decided", "source": "docs/threesix-lineage.md \"Kept as is\""}))),
)]
pub async fn monitor(
    State(app): State<AppState>,
    peer: Peer,
    headers: HeaderMap,
) -> ApiResult<Json<Monitor>> {
    public_read(&app, &headers, peer)?;
    match obs::health(&app).await {
        Health::Up { degraded } => Ok(Json(Monitor {
            status: "ok".to_owned(),
            degraded: degraded.into_iter().map(str::to_owned).collect(),
        })),
        Health::Down(code) => Err(ApiError::Unavailable(code)),
    }
}

pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new().routes(routes!(monitor))
}
