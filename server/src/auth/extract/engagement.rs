//! The `engagementToken` scheme (docs/guidelines/keys.md K3, K4, K13;
//! docs/guidelines/envelopes.md E7; docs/guidelines/cells.md C1, C2): the
//! bearer `selector@host/secret` of an engagement link, for the invite the
//! path names. A wrong secret and an unknown selector are one 401; a proved
//! secret of an invite that was taken, declined, withdrawn or ended is 410.
//! Nothing else about the request is read.

use std::collections::HashMap;

use axum::extract::{FromRequestParts, Path};
use axum::http::request::Parts;

use super::bearer::{Presented, presented, proves};
use crate::error::ApiError;
use crate::ratelimit::Class;
use crate::refusal;
use crate::state::AppState;

/// The proved holder of an open invite's secret.
pub struct EngagementBearer {
    pub selector: String,
    /// The hash that was proved: a write names the invite by both.
    pub secret_hash: [u8; 32],
    /// The room's delivery id.
    pub group_id: String,
}

impl FromRequestParts<AppState> for EngagementBearer {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, app: &AppState) -> Result<Self, ApiError> {
        let refuse = ApiError::Unauthorized(refusal::ENGAGEMENT_TOKEN);
        let named = Path::<HashMap<String, String>>::from_request_parts(parts, &()).await;
        let named = named
            .ok()
            .and_then(|Path(mut params)| params.remove("selector"));
        // Hashed before the lookup, whatever it finds (K4).
        let Presented {
            selector,
            secret_hash,
        } = presented(app, &parts.headers).ok_or(refuse)?;
        let now = app.clock.unix();
        let row = app.store.engagement_get(selector, now).await?;
        // The token names the invite the path names, or it proves nothing.
        let row = row.filter(|row| named.as_deref() == Some(row.selector.as_str()));
        if !proves(&secret_hash, row.as_ref().map(|row| &row.secret_hash)) {
            return Err(refuse);
        }
        let row = row.ok_or(refuse)?;
        // After the proof: a refused request has spent nothing.
        app.limiter
            .check(Class::EngagementBearer, &row.selector, app.clock.now())?;
        if !row.open {
            return Err(ApiError::Gone(refusal::ENGAGEMENT_GONE));
        }
        Ok(EngagementBearer {
            selector: row.selector,
            secret_hash,
            group_id: row.group_id,
        })
    }
}
