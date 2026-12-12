//! A signature whose key the cell cannot look up yet
//! (docs/guidelines/keys.md K1): a registration is signed by the device
//! key in the credential it carries, so the key is in the body. Nothing is
//! verified here. The service that parses the credential verifies the
//! signature against its key with `auth::proved_by`.

use axum::extract::FromRequestParts;
use axum::http::request::Parts;

use crate::auth::signature::{self, SignedRequest};
use crate::auth::signed_target;
use crate::error::ApiError;
use crate::refusal;
use crate::state::AppState;

/// The signature of a request, read and not verified.
pub struct Signed(pub SignedRequest);

impl FromRequestParts<AppState> for Signed {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, app: &AppState) -> Result<Self, ApiError> {
        let refuse = ApiError::Unauthorized(refusal::SIGNATURE);
        let uri = signed_target(app, &parts.headers, &parts.uri).ok_or(refuse)?;
        let signed = signature::parse(&parts.method, &uri, &parts.headers).map_err(|_| refuse)?;
        Ok(Signed(signed))
    }
}
