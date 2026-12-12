//! The body digest (docs/guidelines/keys.md K1, K4; RFC 9530): a request
//! that carries `Content-Digest` is held until its body is known to match.
//! A signature covers the header, so through it the signature covers the
//! body. A request without the header passes untouched: streams and uploads
//! are never held in memory.

use axum::body::{self, Body};
use axum::extract::Request;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;

use super::signature::{CONTENT_DIGEST, SIGNATURE_INPUT};
use super::tokens::{ct_eq, sha256};
use crate::MAX_BODY;
use crate::error::ApiError;
use crate::refusal;

pub async fn check(request: Request, next: Next) -> Response {
    if !request.headers().contains_key(CONTENT_DIGEST) {
        // A signature that names no digest covers no body, so none is
        // passed on. Over HTTP/2 a body needs no header to announce it,
        // and a handler must never read bytes its signature does not
        // cover (K1).
        if request.headers().contains_key(SIGNATURE_INPUT) {
            let (parts, _uncovered) = request.into_parts();
            return next.run(Request::from_parts(parts, Body::empty())).await;
        }
        return next.run(request).await;
    }
    let (parts, body) = request.into_parts();
    let Ok(bytes) = body::to_bytes(body, MAX_BODY).await else {
        return ApiError::TooLarge(refusal::BODY_TOO_LARGE).into_response();
    };
    let digest = format!("sha-256=:{}:", STANDARD.encode(sha256(&bytes)));
    // Exactly one claim: with two, which of them a signature covers would
    // be a guess.
    let mut claims = parts.headers.get_all(CONTENT_DIGEST).iter();
    let claim = claims.next().filter(|_| claims.next().is_none());
    if !claim.is_some_and(|claim| ct_eq(digest.as_bytes(), claim.as_bytes())) {
        return ApiError::Unauthorized(refusal::DIGEST).into_response();
    }
    next.run(Request::from_parts(parts, Body::from(bytes)))
        .await
}
