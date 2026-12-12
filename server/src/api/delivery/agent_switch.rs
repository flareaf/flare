//! The agents switch (docs/guidelines/release.md R7;
//! docs/guidelines/agents.md A7; ARCHITECTURE.md §6): `FLARE_AGENTS` off
//! refuses every operation that makes or renews an agent, and every
//! engagement operation (A8), before it is
//! forwarded and before a signature is read. Listing and revoking agents
//! are not here: a person can always remove one. An agent's own token and
//! signature are refused where they are checked (`service::agents`).

use std::io;

use axum::extract::{MatchedPath, Request, State};
use axum::http::Method;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::api::problem::PROBLEM_JSON;
use crate::service::agents::offered;
use crate::state::AppState;

/// The operations the switch closes, by method and path template exactly
/// as their `#[utoipa::path]` has them.
pub const GATED: &[(Method, &str)] = &[
    (Method::POST, "/v1/pairings"),
    (Method::GET, "/v1/pairings/codes/{code_selector}"),
    (Method::PUT, "/v1/pairings/{pairing_id}/answer"),
    (Method::PUT, "/v1/pairings/{pairing_id}/details"),
    (Method::PUT, "/v1/pairings/{pairing_id}/decision"),
    (Method::GET, "/v1/pairings/{pairing_id}"),
    (Method::PUT, "/v1/agents/{agent_id}/credential"),
    (Method::PUT, "/v1/cells/pairings/{pairing_id}/decision"),
    (Method::POST, "/v1/engagements"),
    (Method::PUT, "/v1/engagements/{selector}/bundle"),
    (Method::DELETE, "/v1/engagements/{selector}"),
    (Method::GET, "/v1/engagements/{selector}"),
    (Method::POST, "/v1/engagements/{selector}/decline"),
    (Method::POST, "/v1/engagements/{selector}/join"),
];

const REFUSED: &str = "This cell does not offer agents (`agents_not_offered`): \
                       `GET /v1/cell` says `agents: false`.";
const ALSO_REFUSED: &str = " Or this cell does not offer agents (`agents_not_offered`).";

fn gated(method: &Method, route: &str) -> bool {
    GATED.iter().any(|(m, path)| m == method && *path == route)
}

/// The layer: a gated operation on a cell with agents off is 503.
pub async fn layer(
    State(app): State<AppState>,
    matched: Option<MatchedPath>,
    request: Request,
    next: Next,
) -> Response {
    let route = matched.as_ref().map(MatchedPath::as_str);
    if route.is_some_and(|route| gated(request.method(), route))
        && let Err(error) = offered(&app)
    {
        return error.into_response();
    }
    next.run(request).await
}

/// Adds the switch's 503 to every gated operation of the delivery
/// document, beside a 503 it already states. A gated route the document
/// does not have fails the generation, so the list cannot drift.
pub fn document(document: &mut Value) -> io::Result<()> {
    for (method, path) in GATED {
        let pointer = format!(
            "/paths/{}/{}/responses",
            path.replace('~', "~0").replace('/', "~1"),
            method.as_str().to_lowercase()
        );
        let responses = document
            .pointer_mut(&pointer)
            .and_then(Value::as_object_mut)
            .ok_or_else(|| io::Error::other(format!("agents switch: no {method} {path}")))?;
        match responses
            .get_mut("503")
            .and_then(|entry| entry.get_mut("description"))
        {
            Some(Value::String(description)) => description.push_str(ALSO_REFUSED),
            _ => {
                let problem = json!({"$ref": "#/components/schemas/Problem"});
                let entry = json!({
                    "description": REFUSED,
                    "content": {PROBLEM_JSON: {"schema": problem}},
                });
                responses.insert("503".to_owned(), entry);
            }
        }
    }
    Ok(())
}
