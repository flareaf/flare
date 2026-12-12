//! Nonces for a peer cell (docs/guidelines/cells.md C5; keys.md K1;
//! ARCHITECTURE.md §7): a batch only the asking cell's key can sign with,
//! so no client sharing its network can drain the nonces it needs.

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::TAG;
use crate::api::problem::{PROBLEM_JSON, Problem};
use crate::api::wire::rfc3339;
use crate::auth::extract::PeerAsking;
use crate::auth::signature::NONCE_TTL_SECS;
use crate::auth::tokens::{b64, random};
use crate::error::ApiResult;
use crate::state::AppState;

/// How many nonces one batch holds.
pub const BATCH: usize = 64;

/// Nonces bound to the cell that asked.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct CellNonces {
    /// Base64url, each signing one request of the asking cell.
    pub nonces: Vec<String>,
    /// RFC 3339. When every one of them ends.
    pub expires_at: String,
}

/// Get nonces for a cell
///
/// Another cell of the same server asks for nonces to sign its next
/// requests with. The request is signed with that cell's key and no nonce,
/// within a minute of now; the 64 nonces are bound to its `keyid`, so a
/// replay of the request only gives that cell more nonces only it can use.
#[utoipa::path(
    post,
    path = "/v1/cells/nonces",
    tag = TAG,
    operation_id = "cell_nonces",
    responses(
        (status = 201, description = "64 nonces for the signer.", body = CellNonces),
        (status = 403, description = "The signature is not from a cell of this server, or it names a nonce.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 429, description = "The cell asked for more batches than its rate allows.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("cellSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 8, "status": "implied", "source": "ARCHITECTURE.md §7"}))),
)]
pub async fn cell_nonces(
    State(app): State<AppState>,
    peer: PeerAsking,
) -> ApiResult<(StatusCode, Json<CellNonces>)> {
    let nonces: Vec<String> = (0..BATCH).map(|_| b64(&random::<32>())).collect();
    let expires_at = app.clock.unix() + NONCE_TTL_SECS;
    let made = app
        .store
        .challenges_create(nonces.clone(), expires_at, peer.keyid);
    made.await?;
    let expires_at = rfc3339(expires_at)?;
    Ok((StatusCode::CREATED, Json(CellNonces { nonces, expires_at })))
}
