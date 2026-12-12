//! The cells of one server: peers, the directory, forwarding and hand-off (docs/guidelines/cells.md C1, C5-C11).

pub mod directory;
pub mod forward;
pub mod handoff;
pub mod pairing;
pub mod peers;

use axum::http::HeaderValue;

use crate::error::{ApiError, ApiResult};

/// A header value this cell writes into a request to another cell.
pub(crate) fn header_value(text: &str) -> ApiResult<HeaderValue> {
    HeaderValue::from_str(text).map_err(|_| ApiError::Internal("cell header"))
}
