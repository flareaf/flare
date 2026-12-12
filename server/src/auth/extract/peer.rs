//! A request signed by another cell of this server (docs/guidelines/cells.md C5; keys.md K1).
//!
//! The `cellSignature` scheme: the `keyid` is the signing cell's host, the
//! key the peers file lists for it, the target this cell's own host, and
//! `flare-statement-digest` what the request states. `PeerCell` also needs
//! a nonce this cell gave, and answers with the peer's next one;
//! `PeerAsking`, for `POST /v1/cells/nonces` alone, is signed with none and
//! charged to the peer's `PeerNonces` bucket. Every refusal is the same
//! 403, never a 401.

use axum::extract::FromRequestParts;
use axum::http::request::Parts;

use crate::auth::signature::{self, SignedRequest, statement_digest};
use crate::auth::{signed_target, spend_with_next, verify_signed};
use crate::error::{ApiError, ApiResult};
use crate::ratelimit::Class;
use crate::refusal;
use crate::state::AppState;

/// The peer cell that signed the request.
pub struct PeerCell {
    /// Its host, as the peers file lists it.
    pub host: String,
}

/// A peer cell that asks for nonces: signed now, over no nonce.
pub struct PeerAsking {
    /// Its host, as the peers file lists it.
    pub host: String,
    /// The `keyid` it signed with: whose the nonces will be.
    pub keyid: String,
}

/// A refused signature is the peer's 403; a storage failure stays the 500
/// it is.
fn forbid(error: ApiError) -> ApiError {
    match error {
        ApiError::Unauthorized(_) => ApiError::Forbidden(refusal::NOT_A_CELL),
        other => other,
    }
}

/// The signature of a peer listed in the peers file, verified now, over
/// what the request states.
fn verified(parts: &Parts, app: &AppState) -> ApiResult<(String, SignedRequest)> {
    let refuse = ApiError::Forbidden(refusal::NOT_A_CELL);
    let uri = signed_target(app, &parts.headers, &parts.uri).ok_or(refuse)?;
    let signed = signature::parse(&parts.method, &uri, &parts.headers).map_err(|_| refuse)?;
    // Which hosts are cells is public (`GET /v1/cell`), so an unknown one is
    // refused at once, with no stand-in key.
    let peer = app.peers.get(&signed.keyid).ok_or(refuse)?;
    verify_signed(app, &signed, &peer.public_key).map_err(forbid)?;
    if signed.statement.as_deref() != Some(statement_digest(&parts.headers).as_str()) {
        return Err(refuse);
    }
    Ok((peer.host.clone(), signed))
}

impl FromRequestParts<AppState> for PeerCell {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, app: &AppState) -> Result<Self, ApiError> {
        let (host, signed) = verified(parts, app)?;
        spend_with_next(app, parts, &signed, true)
            .await
            .map_err(forbid)?;
        Ok(PeerCell { host })
    }
}

impl FromRequestParts<AppState> for PeerAsking {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, app: &AppState) -> Result<Self, ApiError> {
        let (host, signed) = verified(parts, app)?;
        if signed.nonce.is_some() {
            return Err(ApiError::Forbidden(refusal::NOT_A_CELL));
        }
        app.limiter
            .check(Class::PeerNonces, &host, app.clock.now())
            .inspect_err(|_| tracing::warn!(code = "limit_peer_nonces", cell = host.as_str()))?;
        Ok(PeerAsking {
            host,
            keyid: signed.keyid,
        })
    }
}
