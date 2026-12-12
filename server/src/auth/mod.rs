//! Every proof a request can carry (docs/guidelines/keys.md K1 to K4;
//! ARCHITECTURE.md §5): request signatures over a server nonce, the body
//! digest they cover, credential envelopes, and how secrets are hashed and
//! compared. An extractor looks a key up and then calls `check_signed`.
//! Every extractor that reads a request signature takes its target from
//! `signed_target`. A key that is not stored yet proves itself through
//! `extract::Signed` and `proved_by`.

pub mod credential;
pub mod digest;
pub mod extract;
pub mod nonce;
pub mod signature;
pub mod tokens;

use axum::http::request::Parts;
use axum::http::{HeaderMap, Uri};

use crate::error::{ApiError, ApiResult};
use crate::refusal;
use crate::state::AppState;
use nonce::NextNonce;
use signature::SignedRequest;
use tokens::b64;

/// A point on the curve that is nobody's key: the base point. A request
/// that names no key the cell holds is verified against it only so that it
/// costs what any other does; the result is never looked at.
pub(crate) const NO_KEY: [u8; 32] = {
    let mut key = [0x66; 32];
    key[0] = 0x58;
    key
};

/// Whether `key` signed the request, now, over a nonce it may use. Every
/// failure is the same 401, so a caller cannot tell which check failed.
pub async fn check_signed(app: &AppState, signed: &SignedRequest, key: &[u8; 32]) -> ApiResult<()> {
    verify_signed(app, signed, key)?;
    spend_nonce(app, signed, false).await.map(|_| ())
}

/// Whether `key` signed the request, now: the half of `check_signed` that
/// writes nothing. An extractor that limits its caller checks the limit
/// between the halves, so a request over it costs no write.
pub fn verify_signed(app: &AppState, signed: &SignedRequest, key: &[u8; 32]) -> ApiResult<()> {
    let now = app.clock.unix();
    signed
        .verify(key, now)
        .map_err(|_| ApiError::Unauthorized(refusal::SIGNATURE))
}

/// Uses the request's nonce up for its `keyid`, or refuses it when there
/// is none, another key has it, it has expired or it signed a request
/// before: the half of `check_signed` that writes. Only after the signature
/// is verified: an unsigned request must not spend someone's nonce. With
/// `next`, the same write makes the `keyid`'s next nonce and returns it.
pub async fn spend_nonce(
    app: &AppState,
    signed: &SignedRequest,
    next: bool,
) -> ApiResult<Option<String>> {
    let now = app.clock.unix();
    let nonce = signed
        .nonce
        .clone()
        .ok_or(ApiError::Unauthorized(refusal::SIGNATURE))?;
    let next = next.then(|| {
        (
            b64(&tokens::random::<32>()),
            now + signature::NONCE_TTL_SECS,
        )
    });
    let given = next.as_ref().map(|(nonce, _)| nonce.clone());
    let fresh = app
        .store
        .challenge_use(nonce, signed.keyid.clone(), now, next)
        .await?;
    if fresh {
        Ok(given)
    } else {
        Err(ApiError::Unauthorized(refusal::SIGNATURE))
    }
}

/// `spend_nonce` for a request whose answer may carry the next nonce:
/// with `next`, and a slot the `nonce::give` layer left, the same write
/// makes the signer's next nonce and the answer carries it.
pub async fn spend_with_next(
    app: &AppState,
    parts: &Parts,
    signed: &SignedRequest,
    next: bool,
) -> ApiResult<()> {
    let slot = parts.extensions.get::<NextNonce>().filter(|_| next);
    let made = spend_nonce(app, signed, slot.is_some()).await?;
    if let (Some(slot), Some(made)) = (slot, made) {
        slot.set(made);
    }
    Ok(())
}

/// The `@target-uri` of a request made to this cell, or `None` when the
/// request names another host: a signature made for one cell is no
/// signature on another (K1). Names are compared without regard to case
/// and whole, a port included.
pub fn signed_target(app: &AppState, headers: &HeaderMap, uri: &Uri) -> Option<String> {
    let host = signature::host(headers, uri)?;
    if !host.eq_ignore_ascii_case(&app.config.cell_host) {
        return None;
    }
    signature::target_uri(headers, uri)
}

/// Whether the caller holds `key`, a key the cell has not stored and took
/// from the request itself (K1): the request names it as `keyid`, in
/// base64url without padding, and is signed by it. The name is compared
/// first, so a nonce is only ever bound to the key that signed with it.
/// Every failure is the same 401.
pub async fn proved_by(app: &AppState, signed: &SignedRequest, key: &[u8; 32]) -> ApiResult<()> {
    if signed.keyid != b64(key) {
        return Err(ApiError::Unauthorized(refusal::SIGNATURE));
    }
    check_signed(app, signed, key).await
}

#[cfg(test)]
mod tests;
