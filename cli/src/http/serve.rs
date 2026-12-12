//! HTTP/1 behind the sponsor's TLS terminator (ARCHITECTURE.md §6;
//! docs/guidelines/app.md F4; wireframes Q25).

use std::convert::Infallible;
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hyper::body::Incoming;
use hyper::header::HOST;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, StatusCode, Uri};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::time::timeout;

use crate::Outcome;
use crate::out::Out;

use super::State;
use super::oauth;
use super::reply::{Reply, json, problem};
use super::request::{MAX_FORM, body, has_content_type, mcp, one_header};

const MAX_CONNECTIONS: usize = 64;
const HEADER_DEADLINE: Duration = Duration::from_secs(5);
const CONNECTION_DEADLINE: Duration = Duration::from_secs(90);
const SCOPES: [&str; 5] = ["read", "send", "react", "ask", "files"];

pub(super) async fn accept(listener: TcpListener, state: Arc<State>) -> Outcome {
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let permit = Arc::clone(&slots)
            .acquire_owned()
            .await
            .map_err(|_| Out::error("failed", "MCP listener slots closed"))?;
        let (stream, _) = listener
            .accept()
            .await
            .map_err(|_| Out::error("failed", "cannot accept an MCP HTTP connection"))?;
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            let _permit = permit;
            let mut http = http1::Builder::new();
            http.timer(TokioTimer::new())
                .header_read_timeout(HEADER_DEADLINE)
                .max_buf_size(48 * 1024);
            let connection = http.serve_connection(
                TokioIo::new(stream),
                service_fn(move |req| {
                    let state = Arc::clone(&state);
                    async move { Ok::<_, Infallible>(route(state, req).await) }
                }),
            );
            let _ = timeout(CONNECTION_DEADLINE, connection).await;
        });
    }
}

async fn route(state: Arc<State>, req: Request<Incoming>) -> Reply {
    let started = Instant::now();
    let method = match *req.method() {
        Method::GET => "GET",
        Method::POST => "POST",
        _ => "other",
    };
    let path = match req.uri().path() {
        "/.well-known/oauth-protected-resource" => "/.well-known/oauth-protected-resource",
        "/.well-known/oauth-protected-resource/mcp" => "/.well-known/oauth-protected-resource/mcp",
        "/.well-known/oauth-authorization-server" => "/.well-known/oauth-authorization-server",
        "/authorize" => "/authorize",
        "/authorize/wait" => "/authorize/wait",
        "/token" => "/token",
        "/revoke" => "/revoke",
        "/mcp" => "/mcp",
        _ => "unknown",
    };
    let answer = dispatch(state, req, path).await;
    let _ = writeln!(
        std::io::stderr().lock(),
        "mcp-http method={method} path={path} status={} ms={}",
        answer.status().as_u16(),
        started.elapsed().as_millis()
    );
    answer
}

async fn dispatch(state: Arc<State>, req: Request<Incoming>, path: &str) -> Reply {
    if req.uri().authority().is_some() || !host_matches(&state, &req) {
        return problem(
            StatusCode::BAD_REQUEST,
            "invalid_host",
            "use the configured HTTP host",
        );
    }
    if req
        .uri()
        .query()
        .is_some_and(|query| query.len() > MAX_FORM)
    {
        return problem(
            StatusCode::URI_TOO_LONG,
            "query_too_large",
            "request query exceeds the size limit",
        );
    }
    match (req.method(), path) {
        (
            &Method::GET,
            "/.well-known/oauth-protected-resource" | "/.well-known/oauth-protected-resource/mcp",
        ) => json(
            StatusCode::OK,
            &json!({
                "resource": state.resource,
                "authorization_servers": [state.origin()],
                "scopes_supported": SCOPES,
                "bearer_methods_supported": ["header"],
            }),
        ),
        (&Method::GET, "/.well-known/oauth-authorization-server") => metadata(&state),
        (&Method::GET, "/authorize") => oauth::authorize(state, req.uri().query()).await,
        (&Method::GET, "/authorize/wait") => oauth::wait(state, req.uri().query()).await,
        (&Method::POST, "/token" | "/revoke") => form_post(&state, req, path).await,
        (&Method::POST, "/mcp") => {
            let (parts, incoming) = req.into_parts();
            mcp(&state, parts.headers, incoming).await
        }
        _ => problem(StatusCode::NOT_FOUND, "not_found", "no such path"),
    }
}

fn host_matches(state: &State, req: &Request<Incoming>) -> bool {
    let Ok(Some(host)) = one_header(req.headers(), HOST) else {
        return false;
    };
    let Ok(uri) = Uri::builder().authority(host).build() else {
        return false;
    };
    let Some(authority) = uri.authority() else {
        return false;
    };
    if host.contains('@') {
        return false;
    }
    if !state
        .issuer
        .host_str()
        .is_some_and(|expected| authority.host().eq_ignore_ascii_case(expected))
    {
        return false;
    }
    match authority.port_u16() {
        Some(port) => Some(port) == state.issuer.port_or_known_default(),
        None => host == authority.host() && state.issuer.port().is_none(),
    }
}

fn metadata(state: &State) -> Reply {
    let origin = state.origin();
    json(
        StatusCode::OK,
        &json!({
            "issuer": origin,
            "authorization_endpoint": format!("{origin}/authorize"),
            "token_endpoint": format!("{origin}/token"),
            "revocation_endpoint": format!("{origin}/revoke"),
            "response_types_supported": ["code"],
            "grant_types_supported": ["authorization_code", "refresh_token"],
            "code_challenge_methods_supported": ["S256"],
            "token_endpoint_auth_methods_supported": ["none"],
            "revocation_endpoint_auth_methods_supported": ["none"],
            "client_id_metadata_document_supported": true,
            "authorization_response_iss_parameter_supported": true,
            "scopes_supported": SCOPES,
        }),
    )
}

async fn form_post(state: &State, req: Request<Incoming>, path: &str) -> Reply {
    if !has_content_type(req.headers(), "application/x-www-form-urlencoded") {
        return json(StatusCode::BAD_REQUEST, &json!({"error":"invalid_request"}));
    }
    let body = match body(req.into_body(), MAX_FORM).await {
        Ok(body) => body,
        Err(error) => return error.reply(),
    };
    if path == "/token" {
        oauth::token(state, &body).await
    } else {
        oauth::revoke(state, &body).await
    }
}
