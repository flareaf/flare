//! Shared wire vocabulary of the API documents (ARCHITECTURE.md §1, §5):
//! media types, the opaque byte body, how a time is written, and the
//! `x-flare` note every operation carries (see `annotate.rs`).

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use utoipa::ToSchema;

use crate::error::{ApiError, ApiResult};

/// A time as every body carries it: RFC 3339, UTC, to the second.
pub fn rfc3339(unix: i64) -> ApiResult<String> {
    let time = OffsetDateTime::from_unix_timestamp(unix)
        .map_err(|_| ApiError::Internal("a time is out of range"))?;
    time.format(&Rfc3339)
        .map_err(|_| ApiError::Internal("a time could not be written"))
}

/// An MLS message as a raw body (RFC 9420 registers the media type).
pub const MLS: &str = "message/mls";
/// One JSON value per line: the mailbox stream (ARCHITECTURE.md §5).
pub const NDJSON: &str = "application/x-ndjson";
/// Bytes the server keeps without knowing what they are.
pub const OCTETS: &str = "application/octet-stream";
/// A piece of a resumable upload (Resumable Uploads for HTTP).
pub const PARTIAL_UPLOAD: &str = "application/partial-upload";
/// An OAuth token or revocation request (RFC 6749 §4.1.3).
pub const FORM: &str = "application/x-www-form-urlencoded";
/// The sign-in page (wireframe 10.4).
pub const HTML: &str = "text/html";

/// Ciphertext or other bytes the server stores and forwards without
/// reading (ARCHITECTURE.md §1).
#[derive(ToSchema)]
#[schema(value_type = String, format = Binary)]
pub struct Opaque(pub Vec<u8>);
