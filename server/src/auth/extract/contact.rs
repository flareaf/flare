//! The `contactToken` scheme (docs/guidelines/keys.md K3, K4;
//! docs/guidelines/cells.md C1, C2; ARCHITECTURE.md D4): a bearer
//! `selector@host/secret` whose secret hashes to what the account
//! registered. Nothing else about the request is read, so the server does
//! not learn who holds the token. `Claimer` is here too: a claim proves
//! itself with a token or, for the caller's own account, a device
//! signature.

use axum::extract::FromRequestParts;
use axum::http::header;
use axum::http::request::Parts;

use super::Device;
use super::bearer::{Presented, presented, proves};
use crate::error::ApiError;
use crate::ratelimit::Class;
use crate::refusal;
use crate::state::AppState;

/// The right to claim the key packages of one account.
pub struct ContactGrant {
    pub selector: String,
    /// The hash the secret was checked against: a claim names its token by
    /// both, so it spends the token that was proved and no later one.
    pub secret_hash: [u8; 32],
    /// The account that registered the token.
    pub identity_key: [u8; 32],
}

impl FromRequestParts<AppState> for ContactGrant {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, app: &AppState) -> Result<Self, ApiError> {
        // One answer for every failure, and the bearer is in none of them.
        let refuse = ApiError::Unauthorized(refusal::CONTACT_TOKEN);
        // Hashed before the lookup, whatever it finds (K4).
        let Presented {
            selector,
            secret_hash,
        } = presented(app, &parts.headers).ok_or(refuse)?;
        let token = app.store.contact_token_get(selector).await?;
        let now = app.clock.unix();
        // This only reads. The claim reads the token again inside its
        // transaction, which is what settles two claims on one token.
        let live = token.filter(|token| token.expires_at.is_none_or(|end| end > now));
        let matches = proves(&secret_hash, live.as_ref().map(|token| &token.secret_hash));
        match live {
            Some(token) if matches => {
                // After the proof, like every limit: a refused request has
                // spent nothing, and the claim itself comes later.
                let now = app.clock.now();
                app.limiter
                    .check(Class::ContactToken, &token.selector, now)?;
                Ok(ContactGrant {
                    selector: token.selector,
                    secret_hash,
                    identity_key: token.identity_key,
                })
            }
            _ => Err(refuse),
        }
    }
}

/// Who claims key packages: the holder of a contact token, or a device
/// claiming for its own account.
pub enum Claimer {
    Grant(ContactGrant),
    Own(Device),
}

impl FromRequestParts<AppState> for Claimer {
    type Rejection = ApiError;

    /// A request with an `Authorization` header is a token's and is never
    /// read as a signature; one with neither fails as an unsigned request
    /// does.
    async fn from_request_parts(parts: &mut Parts, app: &AppState) -> Result<Self, ApiError> {
        if parts.headers.contains_key(header::AUTHORIZATION) {
            let grant = ContactGrant::from_request_parts(parts, app).await?;
            Ok(Claimer::Grant(grant))
        } else {
            Ok(Claimer::Own(Device::from_request_parts(parts, app).await?))
        }
    }
}
