//! HTTP bounds and bearer authentication (ARCHITECTURE.md §6;
//! docs/guidelines/agents.md A2–A4; docs/guidelines/app.md F4).

use std::future::poll_fn;
use std::pin::Pin;
use std::time::{Duration, Instant};

use hyper::body::{Body, Incoming};
use hyper::header::{AUTHORIZATION, CONTENT_TYPE, HeaderName, ORIGIN, WWW_AUTHENTICATE};
use hyper::{HeaderMap, StatusCode};
use tokio::time::timeout;
use url::Url;

use crate::mcp::{PROTOCOL_VERSION, Request, scope_name};

use super::State;
use super::reply::{Reply, checkpoint, empty, header, json, problem};

const MAX_JSON: usize = 4 * 1024 * 1024;
pub(super) const MAX_FORM: usize = 32 * 1024;
const BODY_DEADLINE: Duration = Duration::from_secs(10);
const VERSION: HeaderName = HeaderName::from_static("mcp-protocol-version");
const METHOD: HeaderName = HeaderName::from_static("mcp-method");
const TOOL: HeaderName = HeaderName::from_static("mcp-name");

// An invalid or repeated header cannot be mistaken for an absent one.
pub(super) fn one_header(headers: &HeaderMap, name: HeaderName) -> Result<Option<&str>, ()> {
    let values = headers.get_all(name);
    let mut values = values.iter();
    let one = values
        .next()
        .map(|header| header.to_str().map_err(|_| ()))
        .transpose()?;
    if values.next().is_some() {
        Err(())
    } else {
        Ok(one)
    }
}

pub(super) fn has_content_type(headers: &HeaderMap, expected: &str) -> bool {
    one_header(headers, CONTENT_TYPE)
        .ok()
        .flatten()
        .is_some_and(|value| {
            value
                .split(';')
                .next()
                .is_some_and(|mime| mime.trim().eq_ignore_ascii_case(expected))
        })
}

pub(super) enum BodyError {
    TooLarge,
    Unreadable,
    Timeout,
}

pub(super) async fn body(mut incoming: Incoming, limit: usize) -> Result<Vec<u8>, BodyError> {
    let result = timeout(BODY_DEADLINE, async {
        if incoming.size_hint().lower() > limit as u64 {
            return Err(BodyError::TooLarge);
        }
        let mut data = Vec::new();
        while let Some(frame) = poll_fn(|cx| Pin::new(&mut incoming).poll_frame(cx)).await {
            let frame = frame.map_err(|_| BodyError::Unreadable)?;
            if let Ok(chunk) = frame.into_data() {
                if chunk.len() > limit - data.len() {
                    return Err(BodyError::TooLarge);
                }
                data.extend_from_slice(&chunk);
            }
        }
        Ok(data)
    })
    .await;
    result.map_err(|_| BodyError::Timeout)?
}

impl BodyError {
    pub(super) fn reply(self) -> Reply {
        let (status, code, detail) = match self {
            Self::TooLarge => (
                StatusCode::PAYLOAD_TOO_LARGE,
                "body_too_large",
                "request body exceeds the size limit",
            ),
            Self::Unreadable => (
                StatusCode::BAD_REQUEST,
                "invalid_body",
                "could not read the request body",
            ),
            Self::Timeout => (
                StatusCode::REQUEST_TIMEOUT,
                "body_timeout",
                "request body deadline elapsed",
            ),
        };
        problem(status, code, detail)
    }
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let (scheme, access) = one_header(headers, AUTHORIZATION).ok()??.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("Bearer") {
        return None;
    }
    let token = access.trim_start_matches(' ');
    let encoded = token.strip_prefix("fha_")?;
    (encoded.len() == 43
        && encoded
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')))
    .then_some(token)
}

fn origin_allowed(state: &State, headers: &HeaderMap, client_id: &str) -> bool {
    match one_header(headers, ORIGIN) {
        Ok(None) => true,
        Ok(Some(origin)) => {
            origin == state.origin()
                || Url::parse(client_id)
                    .is_ok_and(|client| origin == client.origin().ascii_serialization())
        }
        Err(()) => false,
    }
}

fn unauthorized(state: &State) -> Reply {
    let mut reply = problem(
        StatusCode::UNAUTHORIZED,
        "unauthorized",
        "a current bearer token is required",
    );
    header(
        &mut reply,
        WWW_AUTHENTICATE,
        &format!(
            "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource\", scope=\"read\"",
            state.origin(),
        ),
    );
    reply
}

fn insufficient_scope(scope: &str) -> Reply {
    let mut reply = problem(
        StatusCode::FORBIDDEN,
        "insufficient_scope",
        "the token does not grant the tool's role",
    );
    header(
        &mut reply,
        WWW_AUTHENTICATE,
        &format!("Bearer error=\"insufficient_scope\", scope=\"{scope}\""),
    );
    reply
}

pub(super) async fn mcp(state: &State, headers: HeaderMap, incoming: Incoming) -> Reply {
    let start = Instant::now();
    let Some(access) = bearer(&headers) else {
        return unauthorized(state);
    };
    let Ok(grant) = state.core.oauth_check(access, &state.resource).await else {
        return unauthorized(state);
    };
    if !origin_allowed(state, &headers, &grant.client_id) {
        return problem(
            StatusCode::FORBIDDEN,
            "origin_forbidden",
            "the origin is not allowed",
        );
    }
    if one_header(&headers, VERSION) != Ok(Some(PROTOCOL_VERSION)) {
        return problem(
            StatusCode::BAD_REQUEST,
            "unsupported_protocol",
            "MCP-Protocol-Version must be 2026-07-28",
        );
    }
    if !has_content_type(&headers, "application/json") {
        return problem(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "invalid_content_type",
            "send application/json",
        );
    }
    let bytes = match body(incoming, MAX_JSON).await {
        Ok(bytes) => bytes,
        Err(error) => return error.reply(),
    };
    let request = match Request::parse(&bytes) {
        Ok(request) => request,
        Err(fault) => return json(StatusCode::BAD_REQUEST, &fault),
    };
    drop(bytes);
    let tool_matches = match one_header(&headers, TOOL) {
        Ok(None) => true,
        Ok(Some(tool)) => request.tool_name() == Some(tool),
        Err(()) => false,
    };
    if one_header(&headers, METHOD) != Ok(Some(request.method.as_str()))
        || !tool_matches
        || !request.supports_protocol()
    {
        return problem(
            StatusCode::BAD_REQUEST,
            "mcp_header_mismatch",
            "MCP headers and the request body must agree",
        );
    }
    let work = request.plan(start);
    let role = work.as_ref().and_then(|work| work.role());
    if let Some(role) = role
        && !grant.roles.contains(&role)
    {
        return insufficient_scope(scope_name(role));
    }
    let _ = state.core.host_oauth_used(&grant.client_id, false).await;
    let host = if work.is_some() {
        match state.host(&grant.family).await {
            Ok(host) => Some(host),
            Err(_) => {
                return problem(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "mailbox_unavailable",
                    "cannot read the mailbox cursor",
                );
            }
        }
    } else {
        None
    };
    // The caller could have streamed the body slowly; do not run work using
    // a grant that ended while reading, parsing, or preparing it.
    // A family whose grant fails here forgets any attachment text it kept.
    let forget = || {
        if let Some(host) = &host {
            host.forget_text();
        }
    };
    let Ok(live) = state.core.oauth_check(access, &state.resource).await else {
        forget();
        return unauthorized(state);
    };
    if let Some(role) = role
        && !live.roles.contains(&role)
    {
        forget();
        return insufficient_scope(scope_name(role));
    }
    let Some((work, host)) = work.zip(host) else {
        return empty(StatusCode::ACCEPTED);
    };
    let (value, advance) = work.run(&host, start).await.into_response();
    let mut reply = json(StatusCode::OK, &value);
    // A wait can span credential expiry, revocation, or app sign-out.
    // Recheck after serialization, immediately before handing the body off.
    let Ok(live) = state.core.oauth_check(access, &state.resource).await else {
        host.forget_text();
        return unauthorized(state);
    };
    if let Some(role) = role
        && !live.roles.contains(&role)
    {
        host.forget_text();
        return insufficient_scope(scope_name(role));
    }
    checkpoint(&mut reply, advance);
    reply
}
