//! The next nonce (docs/guidelines/keys.md K1): a nonce signs one request,
//! and the answer to a request a device's or a cell's signature proved
//! carries the next one in `Flare-Nonce`, bound to that signer, so a signer pays for a challenge only when it has no
//! nonce left. The extractor that proves the signer makes the next nonce
//! in the write that spends this one (`auth::spend_with_next`), and puts it
//! in a slot the layer gave the request; a registration puts the new
//! device's first one there. The layer copies it onto the answer, whatever
//! the answer is.

use std::sync::{Arc, OnceLock};

use axum::extract::Request;
use axum::http::{HeaderName, HeaderValue};
use axum::middleware::Next;
use axum::response::Response;

use crate::auth::signature::NONCE_TTL_SECS;
use crate::auth::tokens::{b64, random};
use crate::state::AppState;

/// The header that carries the next nonce.
pub const FLARE_NONCE: HeaderName = HeaderName::from_static("flare-nonce");

/// The next nonce, once a device's or a cell's signature proved the
/// request.
#[derive(Clone, Default)]
pub struct NextNonce(Arc<OnceLock<String>>);

impl NextNonce {
    /// Gives the request's answer `nonce`. Only the first one counts.
    pub fn set(&self, nonce: String) {
        let _ = self.0.set(nonce);
    }

    /// Makes the first nonce of a device the request just registered, which
    /// no signature named yet, and gives it to the answer. Nothing when it
    /// cannot be stored: the device asks for a challenge.
    pub async fn first(&self, app: &AppState, device_id: String) {
        let nonce = b64(&random::<32>());
        let expires_at = app.clock.unix() + NONCE_TTL_SECS;
        let stored = app
            .store
            .challenge_create(nonce.clone(), expires_at, Some(device_id));
        if stored.await.is_ok() {
            self.set(nonce);
        }
    }
}

/// The layer: gives the request an empty slot and, when a device's or a
/// cell's signature filled it, answers with what it holds.
pub async fn give(mut request: Request, next: Next) -> Response {
    let slot = NextNonce::default();
    request.extensions_mut().insert(slot.clone());
    let mut response = next.run(request).await;
    if let Some(value) = slot
        .0
        .get()
        .and_then(|nonce| HeaderValue::from_str(nonce).ok())
    {
        response.headers_mut().insert(FLARE_NONCE, value);
    }
    response
}
