//! Where what a forwardable request names lives (docs/guidelines/cells.md C2, C7, C8).
//!
//! The row of `ROUTES` says which part of the request names the home: an
//! address in the path, a bearer token, a code's first digit or the
//! `Flare-Group` header. The address alone says whether to forward.

use std::collections::HashMap;

use axum::extract::{FromRequestParts, Path};
use axum::http::request::Parts;
use axum::http::{HeaderName, Method};

use super::Target;
use super::routes::row;
use super::statement::one;
use crate::address::{Address, AgentId, GroupId};
use crate::auth::extract::bearer;
use crate::cells::directory::{directory_route, is_directory};
use crate::error::{ApiError, ApiResult};
use crate::refusal;
use crate::state::AppState;

/// Where what a request names lives.
pub(super) enum Home {
    Here,
    Peer(String),
    /// A host that is no cell of this server.
    Nowhere,
    /// Nothing the target reads names a cell: the handler answers for it.
    Unnamed,
}

/// The host of an address, if `text` is one.
fn host_of(text: &str) -> Option<String> {
    let address: Address = text.parse().ok()?;
    Some(address.host().to_owned())
}

async fn param(parts: &mut Parts, name: &str) -> Option<String> {
    let found = Path::<HashMap<String, String>>::from_request_parts(parts, &()).await;
    found.ok()?.0.remove(name)
}

pub(super) async fn home(app: &AppState, parts: &mut Parts, target: Target) -> Home {
    let host = match target {
        Target::PathAddress(name) => param(parts, name).await.as_deref().and_then(host_of),
        Target::Bearer => bearer(&parts.headers)
            .and_then(|text| text.split_once('/'))
            .and_then(|(address, _)| host_of(address)),
        Target::GroupHeader => {
            one(&parts.headers, &HeaderName::from_static("flare-group")).and_then(host_of)
        }
        Target::CellNumber(name) => {
            let code = param(parts, name).await;
            let digit = code.and_then(|code| code.chars().next()?.to_digit(10));
            let Some(number) = digit.and_then(|digit| u8::try_from(digit).ok()) else {
                return Home::Unnamed;
            };
            if number == app.config.cell_number {
                return Home::Here;
            }
            let Some(peer) = app.peers.by_number(number) else {
                return Home::Unnamed;
            };
            Some(peer.host.clone())
        }
    };
    let Some(host) = host else {
        return Home::Unnamed;
    };
    if host.eq_ignore_ascii_case(&app.config.cell_host) {
        return Home::Here;
    }
    match app.peers.get(&host) {
        Some(peer) => Home::Peer(peer.host.clone()),
        None => Home::Nowhere,
    }
}

/// Whether a peer may send this route here: a row whose target is this
/// cell, a directory route on the directory, or a request to connect.
pub(super) async fn forwarded_here(app: &AppState, route: Option<&str>, parts: &mut Parts) -> bool {
    let Some(route) = route else {
        return false;
    };
    if let Some(target) = row(&parts.method, route).map(|row| row.target) {
        return matches!(home(app, parts, target).await, Home::Here);
    }
    if directory_route(&parts.method, route) {
        return is_directory(&app.config);
    }
    parts.method == Method::POST && route == "/v1/requests"
}

/// The references under which the group a request names, by its path's
/// `group_id` or else its one `Flare-Group` header, welcomed this cell's
/// agent (docs/guidelines/agents.md A1). None is the token's 403.
pub(super) async fn agent_refs(
    app: &AppState,
    parts: &mut Parts,
    agent_id: &AgentId,
) -> ApiResult<Vec<String>> {
    let refuse = ApiError::Forbidden(refusal::AGENT_NOT_FOR_GROUP);
    let named = match param(parts, "group_id").await {
        Some(text) => Some(text),
        None => one(&parts.headers, &HeaderName::from_static("flare-group")).map(str::to_owned),
    };
    let group_id: GroupId = named.and_then(|text| text.parse().ok()).ok_or(refuse)?;
    let refs = app
        .store
        .handed_refs(group_id.to_string(), agent_id.to_string());
    let refs = refs.await?;
    if refs.is_empty() {
        return Err(ApiError::Forbidden(refusal::AGENT_NOT_FOR_GROUP));
    }
    Ok(refs)
}
