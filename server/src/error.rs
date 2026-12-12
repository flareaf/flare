//! How a handler fails (docs/threesix-lineage.md "Kept as is"; ARCHITECTURE.md
//! §7): one error type for every handler and service. `Problem` stays the
//! wire body; the cause of a 500 goes to the log and never to the client.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use crate::api::problem::Problem;
use crate::refusal::{self, Refusal};
use crate::store::StoreError;

/// A refusal. Each variant is one status and carries the refusal its body
/// says, except for `Internal`, whose text is the cause and is only logged:
/// its body is `refusal::INTERNAL`. A 429 carries the whole seconds to wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiError {
    BadRequest(Refusal),
    Unauthorized(Refusal),
    Forbidden(Refusal),
    NotFound(Refusal),
    Conflict(Refusal),
    Timeout(Refusal),
    Gone(Refusal),
    TooLarge(Refusal),
    Unprocessable(Refusal),
    RateLimited { refusal: Refusal, retry_after: u32 },
    Unavailable(Refusal),
    Internal(&'static str),
}

pub type ApiResult<T> = Result<T, ApiError>;

impl From<ApiError> for Problem {
    fn from(error: ApiError) -> Problem {
        let (status, refusal) = match error {
            ApiError::BadRequest(refusal) => (StatusCode::BAD_REQUEST, refusal),
            ApiError::Unauthorized(refusal) => (StatusCode::UNAUTHORIZED, refusal),
            ApiError::Forbidden(refusal) => (StatusCode::FORBIDDEN, refusal),
            ApiError::NotFound(refusal) => (StatusCode::NOT_FOUND, refusal),
            ApiError::Conflict(refusal) => (StatusCode::CONFLICT, refusal),
            ApiError::Timeout(refusal) => (StatusCode::REQUEST_TIMEOUT, refusal),
            ApiError::Gone(refusal) => (StatusCode::GONE, refusal),
            ApiError::TooLarge(refusal) => (StatusCode::PAYLOAD_TOO_LARGE, refusal),
            ApiError::Unprocessable(refusal) => (StatusCode::UNPROCESSABLE_ENTITY, refusal),
            ApiError::RateLimited {
                refusal,
                retry_after,
            } => {
                let mut problem = Problem::of(StatusCode::TOO_MANY_REQUESTS, &refusal);
                problem.retry_after = Some(retry_after);
                return problem;
            }
            ApiError::Unavailable(refusal) => (StatusCode::SERVICE_UNAVAILABLE, refusal),
            // The cause is dropped from the body here, so here is where it
            // is logged.
            ApiError::Internal(cause) => {
                tracing::error!(cause, "internal error");
                (StatusCode::INTERNAL_SERVER_ERROR, refusal::INTERNAL)
            }
        };
        Problem::of(status, &refusal)
    }
}

/// The answer when a service has nothing more to say about a storage
/// failure. A service that wants another answer matches on the `StoreError`
/// before it uses `?`.
impl From<StoreError> for ApiError {
    fn from(error: StoreError) -> ApiError {
        match error {
            StoreError::NotFound => ApiError::NotFound(refusal::NO_SUCH_RECORD),
            StoreError::Conflict => ApiError::Conflict(refusal::ALREADY_EXISTS),
            StoreError::Refused(refusal::SIGNATURE) => ApiError::Unauthorized(refusal::SIGNATURE),
            error => {
                tracing::error!(%error, "storage error");
                ApiError::Internal("storage")
            }
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        Problem::from(self).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WHY: Refusal = Refusal {
        code: "why",
        detail: "the reason",
    };

    #[test]
    fn each_variant_maps_to_its_status() {
        let cases = [
            (ApiError::Unauthorized(WHY), 401, "Unauthorized"),
            (ApiError::Forbidden(WHY), 403, "Forbidden"),
            (ApiError::NotFound(WHY), 404, "Not Found"),
            (ApiError::Conflict(WHY), 409, "Conflict"),
            (ApiError::Timeout(WHY), 408, "Request Timeout"),
            (ApiError::Gone(WHY), 410, "Gone"),
            (ApiError::TooLarge(WHY), 413, "Content Too Large"),
            (ApiError::Unprocessable(WHY), 422, "Unprocessable Content"),
            (
                ApiError::RateLimited {
                    refusal: WHY,
                    retry_after: 1,
                },
                429,
                "Too Many Requests",
            ),
            (ApiError::Unavailable(WHY), 503, "Service Unavailable"),
            (ApiError::Internal("why"), 500, "Internal Server Error"),
        ];
        for (error, status, title) in cases {
            let problem = Problem::from(error);
            assert_eq!(problem.status, status);
            assert_eq!(problem.title, title);
            assert_eq!(problem.kind, "about:blank");
            assert_eq!(error.into_response().status().as_u16(), status);
        }
        let problem = Problem::from(ApiError::Conflict(WHY));
        assert_eq!(problem.code, "why");
        assert_eq!(problem.detail.as_deref(), Some("the reason"));
    }

    #[test]
    fn internal_hides_its_cause() -> Result<(), serde_json::Error> {
        let body = serde_json::to_string(&Problem::from(ApiError::Internal("disk is full")))?;
        assert!(!body.contains("disk"));
        assert!(body.contains(refusal::INTERNAL.detail));
        assert!(body.contains(r#""code":"internal""#));
        Ok(())
    }

    #[test]
    fn store_errors_map_to_api_errors() {
        let cases = [
            (
                StoreError::NotFound,
                ApiError::NotFound(refusal::NO_SUCH_RECORD),
            ),
            (
                StoreError::Conflict,
                ApiError::Conflict(refusal::ALREADY_EXISTS),
            ),
            (StoreError::Task, ApiError::Internal("storage")),
            (StoreError::Migration("why"), ApiError::Internal("storage")),
            (
                StoreError::Db(rusqlite::Error::QueryReturnedNoRows),
                ApiError::Internal("storage"),
            ),
        ];
        for (store_error, api_error) in cases {
            assert_eq!(ApiError::from(store_error), api_error);
        }
    }
}
