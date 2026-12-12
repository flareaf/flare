//! Cross-origin calls from the site (docs/guidelines/envelopes.md E7;
//! docs/guidelines/agents.md A7): the engagement page on `flareaf.com` reads
//! the token from the link's fragment and fetches or declines with it, in
//! the browser. Only those two operations answer a page of another origin,
//! and only the site's origins, each matched exactly; no credentials, and
//! `Authorization` is the one header a page may send.

use axum::extract::{MatchedPath, Request};
use axum::http::header::{
    ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
    ACCESS_CONTROL_MAX_AGE, ACCESS_CONTROL_REQUEST_METHOD, ORIGIN, VARY,
};
use axum::http::{HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

/// The site's origins: production, staging, and `make site` on loopback.
pub const SITE_ORIGINS: &[&str] = &[
    "https://flareaf.com",
    "https://staging.flareaf.com",
    "http://localhost:4180",
    "http://127.0.0.1:4180",
];

/// The operations a page of the site calls, by method and path template.
const FROM_SITE: &[(Method, &str)] = &[
    (Method::GET, "/v1/engagements/{selector}"),
    (Method::POST, "/v1/engagements/{selector}/decline"),
];

/// How long a browser may keep a preflight's answer, in seconds.
const PREFLIGHT_KEPT: HeaderValue = HeaderValue::from_static("600");

fn site_origin(request: &Request) -> Option<HeaderValue> {
    let origin = request.headers().get(ORIGIN)?;
    let text = origin.to_str().ok()?;
    SITE_ORIGINS.contains(&text).then(|| origin.clone())
}

/// Answers a preflight for a site operation from a site origin, and marks
/// the answer to the call itself as readable by that origin.
pub async fn layer(matched: Option<MatchedPath>, request: Request, next: Next) -> Response {
    let route = matched.as_ref().map(MatchedPath::as_str);
    let origin = site_origin(&request);
    let allowed = |method: &Method| {
        FROM_SITE
            .iter()
            .any(|(m, path)| m == method && Some(*path) == route)
    };
    if request.method() == Method::OPTIONS {
        let asked = request
            .headers()
            .get(ACCESS_CONTROL_REQUEST_METHOD)
            .and_then(|value| Method::from_bytes(value.as_bytes()).ok());
        return match (origin, asked.filter(|method| allowed(method))) {
            (Some(origin), Some(method)) => preflight(origin, &method),
            _ => next.run(request).await,
        };
    }
    let readable = origin.filter(|_| allowed(request.method()));
    let mut response = next.run(request).await;
    if let Some(origin) = readable {
        let headers = response.headers_mut();
        headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        headers.append(VARY, HeaderValue::from_static("origin"));
    }
    response
}

fn preflight(origin: HeaderValue, method: &Method) -> Response {
    let mut response = StatusCode::NO_CONTENT.into_response();
    let headers = response.headers_mut();
    headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    if let Ok(method) = HeaderValue::from_str(method.as_str()) {
        headers.insert(ACCESS_CONTROL_ALLOW_METHODS, method);
    }
    let authorization = HeaderValue::from_static("authorization");
    headers.insert(ACCESS_CONTROL_ALLOW_HEADERS, authorization);
    headers.insert(ACCESS_CONTROL_MAX_AGE, PREFLIGHT_KEPT);
    headers.append(VARY, HeaderValue::from_static("origin"));
    response
}
