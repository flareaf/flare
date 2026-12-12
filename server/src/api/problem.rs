//! The error body and the stub answer (docs/threesix-lineage.md "Kept as
//! is"): RFC 9457 problem details, the layer that gives one to every
//! refusal, and `NotBuilt`, the 501 of a proposed operation of the delivery
//! service, which has no handler.

#![allow(clippy::disallowed_types)]

use axum::Json;
use axum::body;
use axum::http::{HeaderValue, StatusCode, header};

use crate::refusal::{self, Refusal};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use utoipa::ToSchema;

/// The media type of a [`Problem`] body; use it as `content_type` in
/// `responses(...)`.
pub const PROBLEM_JSON: &str = "application/problem+json";

/// The most text taken from a refusal that was not a problem. What axum
/// writes is a sentence about the request.
const MAX_DETAIL: usize = 1024;

/// An RFC 9457 problem details object.
#[derive(Debug, Serialize, ToSchema)]
pub struct Problem {
    /// A URI reference that identifies the problem type.
    #[serde(rename = "type")]
    #[schema(example = "about:blank")]
    pub kind: String,
    /// A short summary of the problem type, the same for every occurrence.
    #[schema(example = "Not Implemented")]
    pub title: String,
    /// The HTTP status code of this response.
    #[schema(example = 501)]
    pub status: u16,
    /// What refused the request: one of a closed list, the same for every
    /// occurrence of this refusal. A client matches it; it never matches
    /// `detail`.
    #[schema(example = "epoch_moved_on")]
    pub code: &'static str,
    /// What went wrong in this occurrence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// The whole seconds to wait before sending again, written as
    /// `Retry-After`; never in the body.
    #[serde(skip)]
    #[schema(ignore)]
    pub retry_after: Option<u32>,
}

impl Problem {
    /// The problem a status is, with a refusal of the closed list: its code
    /// and its detail.
    pub fn of(status: StatusCode, refusal: &Refusal) -> Problem {
        Problem::new(status, refusal.code, Some(refusal.detail.to_owned()))
    }

    /// The problem a status is, with `code`: private, so a body's code
    /// comes from the closed list (`of`, or `problems` with the generic
    /// code of a status).
    fn new(status: StatusCode, code: &'static str, detail: Option<String>) -> Problem {
        Problem {
            kind: "about:blank".to_owned(),
            title: title(status).to_owned(),
            status: status.as_u16(),
            code,
            detail,
            retry_after: None,
        }
    }
}

/// A status in words, as RFC 9110 names it.
fn title(status: StatusCode) -> &'static str {
    match status {
        // The two names RFC 9110 changed and the `http` crate kept.
        StatusCode::PAYLOAD_TOO_LARGE => "Content Too Large",
        StatusCode::UNPROCESSABLE_ENTITY => "Unprocessable Content",
        status => status.canonical_reason().unwrap_or("Error"),
    }
}

impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let retry_after = self.retry_after;
        let mut response =
            (status, [(header::CONTENT_TYPE, PROBLEM_JSON)], Json(self)).into_response();
        if let Some(seconds) = retry_after {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
        }
        response
    }
}

/// Makes every refusal a problem. A handler's own refusal already is one.
/// What axum answers by itself is not: a body it cannot read, a query it
/// cannot parse, an unknown path, a wrong method, a body over its limit. It
/// gets its problem here, with the code of its status (`refusal::GENERIC`),
/// the status it had and its headers (`Allow`
/// on a 405); the sentence axum wrote about the request becomes the detail.
/// Mounted around every route and the fallback, so no refusal leaves as
/// anything else.
pub async fn problems(response: Response) -> Response {
    let status = response.status();
    let refusal = status.is_client_error() || status.is_server_error();
    let kind = response.headers().get(header::CONTENT_TYPE);
    if !refusal || kind.is_some_and(|kind| kind == PROBLEM_JSON) {
        return response;
    }
    let (parts, body) = response.into_parts();
    let text = body::to_bytes(body, MAX_DETAIL).await.ok();
    let text = text.and_then(|bytes| String::from_utf8(bytes.to_vec()).ok());
    let detail = text.filter(|text| !text.is_empty());
    let mut problem =
        Problem::new(status, refusal::generic(status.as_u16()), detail).into_response();
    for (name, value) in &parts.headers {
        if name != header::CONTENT_TYPE && name != header::CONTENT_LENGTH {
            problem.headers_mut().insert(name, value.clone());
        }
    }
    problem
}

/// The answer of an operation with no handler: `501` with a [`Problem`].
#[derive(Debug, Clone, Copy)]
pub struct NotBuilt;

impl IntoResponse for NotBuilt {
    fn into_response(self) -> Response {
        Problem::of(StatusCode::NOT_IMPLEMENTED, &refusal::NOT_BUILT).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_title_is_the_status_in_rfc_9110_words() {
        let cases = [
            (400, "Bad Request"),
            (405, "Method Not Allowed"),
            (408, "Request Timeout"),
            (413, "Content Too Large"),
            (415, "Unsupported Media Type"),
            (422, "Unprocessable Content"),
            (501, "Not Implemented"),
        ];
        for (code, words) in cases {
            let status = StatusCode::from_u16(code).unwrap_or_default();
            assert_eq!(Problem::new(status, "why", None).title, words);
        }
    }
}
