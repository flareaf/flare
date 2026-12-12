//! The statement a cell makes when it forwards, and how a peer's is read (docs/guidelines/cells.md C5, C8; docs/guidelines/delivery.md D9; ARCHITECTURE.md §7).
//!
//! Five headers: `Flare-Forwarded-By`, the forwarding cell's host;
//! `Flare-Authenticated: <device address>`, the person's device it
//! verified, only where its row says the home needs it, and with
//! `; identity=<identity key>` only on a handle write; `Flare-Agent: <agent
//! address>; refs=<member_ref>[,<member_ref>...]`, an agent of its own
//! whose token it checked and whose rate it counted, and the references the
//! group's home welcomed it under; `Flare-Network`, its client's network as
//! a key that is not an address; and `Flare-Request-Id`, its id for the
//! request. A client's request never carries them past this cell's layer.

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, Method, header};

use super::routes::row;
use super::target::forwarded_here;
use super::{Forwarded, ForwardedAuth, ForwardedNetwork};
use crate::address::{AgentId, DeviceId};
use crate::auth::extract::PeerCell;
use crate::auth::tokens::{b64, sha256, unb64};
use crate::cells::peers::PeerClient;
use crate::error::{ApiError, ApiResult};
use crate::refusal;
use crate::state::AppState;

pub const FORWARDED_BY: HeaderName = HeaderName::from_static("flare-forwarded-by");
pub const AUTHENTICATED: HeaderName = HeaderName::from_static("flare-authenticated");
pub const AGENT: HeaderName = HeaderName::from_static("flare-agent");
pub const NETWORK: HeaderName = HeaderName::from_static("flare-network");
pub const REQUEST_ID: HeaderName = HeaderName::from_static("flare-request-id");

/// The length of a stated network: 32 bytes in base64url.
const NETWORK_LEN: usize = 43;
/// A request id: `address::random_local`'s 26 characters of base32.
const ID_LEN: usize = 26;

/// An agent of the forwarding cell, as that cell states it: the home checks
/// that one of the references is still a member of the group from `from`
/// (docs/guidelines/agents.md A1, A6).
#[derive(Debug, Clone)]
pub struct ForwardedAgent {
    pub agent_id: AgentId,
    pub member_refs: Vec<String>,
    /// The cell that signed the statement.
    pub from: String,
}

/// Removes every statement header from a request no peer signed (C8).
pub fn strip(headers: &mut HeaderMap) {
    for name in [FORWARDED_BY, AUTHENTICATED, AGENT, NETWORK, REQUEST_ID] {
        headers.remove(name);
    }
}

/// `Flare-Agent` for `agent_id` under `refs`.
pub fn agent(agent_id: &AgentId, refs: &[String]) -> String {
    format!("{agent_id}; refs={}", refs.join(","))
}

/// A `Flare-Agent` value, if it is one: an agent address and at least one
/// reference, none of them empty.
pub fn parse_agent(text: &str) -> Option<(AgentId, Vec<String>)> {
    let (agent, refs) = text.split_once("; refs=")?;
    let agent_id: AgentId = agent.parse().ok()?;
    let refs: Vec<String> = refs.split(',').map(str::to_owned).collect();
    if refs.iter().any(String::is_empty) {
        return None;
    }
    Some((agent_id, refs))
}

/// The one value of `name`, as text; `None` for none, two, or one that is
/// not text.
pub fn one<'a>(headers: &'a HeaderMap, name: &HeaderName) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next().filter(|_| values.next().is_none())?;
    value.to_str().ok()
}

/// `Flare-Authenticated` for `auth`.
pub fn authenticated(auth: &ForwardedAuth) -> String {
    match &auth.identity_key {
        Some(key) => format!("{}; identity={}", auth.device_id, b64(key)),
        None => auth.device_id.to_string(),
    }
}

/// A `Flare-Authenticated` value, if it is one.
pub fn parse_authenticated(text: &str) -> Option<ForwardedAuth> {
    let (device, identity) = match text.split_once("; identity=") {
        Some((device, identity)) => (device, Some(identity)),
        None => (text, None),
    };
    let device_id: DeviceId = device.parse().ok()?;
    let identity_key = match identity {
        Some(identity) => Some(unb64(identity)?.try_into().ok()?),
        None => None,
    };
    Some(ForwardedAuth {
        device_id,
        identity_key,
    })
}

/// Whether a request takes or frees a handle: the one write whose
/// statement names the account, which the directory checks is the
/// forwarding cell's.
pub(crate) fn handle_write(method: &Method, route: Option<&str>) -> bool {
    matches!(*method, Method::PUT | Method::DELETE) && route == Some("/v1/handles/{handle}")
}

/// Whether a request takes an engagement's seat: its statement names the
/// account, since a seat may be for one account alone
/// (docs/guidelines/keys.md K13), and the forwarding cell records the
/// member the home added.
pub(crate) fn engagement_join(method: &Method, route: Option<&str>) -> bool {
    *method == Method::POST && route == Some("/v1/engagements/{selector}/join")
}

/// Whether the statement of a forwarded request names the device's
/// account.
pub(crate) fn states_account(method: &Method, route: Option<&str>) -> bool {
    handle_write(method, route) || engagement_join(method, route)
}

/// What this cell states to the peer `host` of a client whose limiter key
/// is `network`: SHA-256 over the client's secret, the host, a zero byte
/// and the key, in base64url. The peer can bucket by it and cannot compare
/// it across peers or across this cell's restarts (decision 33).
pub fn network_for(client: &PeerClient, host: &str, network: &str) -> String {
    let mut keyed = client.network_secret.to_vec();
    keyed.extend_from_slice(host.as_bytes());
    keyed.push(0);
    keyed.extend_from_slice(network.as_bytes());
    b64(&sha256(&keyed))
}

/// The 32 bytes of a stated network, if `text` is one.
pub fn stated_network(text: &str) -> Option<[u8; 32]> {
    if text.len() != NETWORK_LEN {
        return None;
    }
    unb64(text)?.try_into().ok()
}

/// Whether `text` is a request id as `obs::request_id` makes one.
pub fn is_request_id(text: &str) -> bool {
    let base32 = |byte: u8| byte.is_ascii_lowercase() || (b'2'..=b'7').contains(&byte);
    text.len() == ID_LEN && text.bytes().all(base32)
}

/// The peer whose cell signature the request carries. An upload's piece is
/// the one body no signature covers, on one cell or two: its signature is
/// over its head alone, so its body's framing is set aside while it is
/// checked.
async fn signer(app: &AppState, route: Option<&str>, parts: &mut Parts) -> ApiResult<PeerCell> {
    let piece = parts.method == Method::PATCH && route == Some("/v1/uploads/{upload_id}");
    if !piece {
        return PeerCell::from_request_parts(parts, app).await;
    }
    let framing = [header::CONTENT_LENGTH, header::TRANSFER_ENCODING];
    let kept: Vec<_> = framing
        .iter()
        .flat_map(|name| {
            parts
                .headers
                .get_all(name)
                .iter()
                .map(|value| (name.clone(), value.clone()))
        })
        .collect();
    for name in &framing {
        parts.headers.remove(name);
    }
    let peer = PeerCell::from_request_parts(parts, app).await;
    for (name, value) in kept {
        parts.headers.append(name, value);
    }
    peer
}

/// The inbound half for a request that says a peer forwarded it (C8).
pub(super) async fn inbound(
    app: &AppState,
    route: Option<&str>,
    parts: &mut Parts,
) -> ApiResult<()> {
    let by = one(&parts.headers, &FORWARDED_BY).map(str::to_owned);
    let peer = signer(app, route, parts).await?;
    if !by.is_some_and(|by| by.eq_ignore_ascii_case(&peer.host)) {
        return Err(ApiError::Forbidden(refusal::FORWARDED_BY_ANOTHER_CELL));
    }
    if !forwarded_here(app, route, parts).await {
        tracing::warn!(code = "forward_loop", "forward refused");
        return Err(ApiError::Forbidden(refusal::FORWARD_LOOP));
    }
    let handle_write = handle_write(&parts.method, route);
    let states = handle_write
        || route
            .and_then(|route| row(&parts.method, route))
            .is_some_and(|row| row.states_device);
    let auth = match parts.headers.contains_key(AUTHENTICATED) {
        false => None,
        true if !states => {
            return Err(ApiError::Forbidden(refusal::ROUTE_STATES_NO_DEVICE));
        }
        true => {
            let text = one(&parts.headers, &AUTHENTICATED);
            let auth = text.and_then(parse_authenticated);
            let homed = |auth: &ForwardedAuth| {
                let host = auth.device_id.address().host();
                host.eq_ignore_ascii_case(&peer.host)
            };
            let named = states_account(&parts.method, route);
            let account = |auth: &ForwardedAuth| auth.identity_key.is_some() == named;
            let refuse = ApiError::Forbidden(refusal::DEVICE_NOT_OF_SIGNER);
            Some(auth.filter(homed).filter(account).ok_or(refuse)?)
        }
    };
    let agent = match parts.headers.contains_key(AGENT) {
        false => None,
        true => {
            let stated = one(&parts.headers, &AGENT).and_then(parse_agent);
            let homed = |(agent_id, _): &(AgentId, Vec<String>)| {
                agent_id.address().host().eq_ignore_ascii_case(&peer.host)
            };
            let refuse = ApiError::Forbidden(refusal::AGENT_NOT_OF_SIGNER);
            let (agent_id, member_refs) = stated.filter(homed).ok_or(refuse)?;
            Some(ForwardedAgent {
                agent_id,
                member_refs,
                from: peer.host.clone(),
            })
        }
    };
    if let (
        true,
        Some(ForwardedAuth {
            identity_key: Some(key),
            ..
        }),
    ) = (handle_write, &auth)
    {
        let home = app.store.home_get(*key).await?;
        if home.as_deref() != Some(peer.host.as_str()) {
            return Err(ApiError::Forbidden(refusal::NOT_THE_ACCOUNTS_HOME));
        }
    }
    let network = one(&parts.headers, &NETWORK)
        .filter(|text| stated_network(text).is_some())
        .ok_or(ApiError::Forbidden(refusal::NETWORK_INVALID))?
        .to_owned();
    if let Some(id) = one(&parts.headers, &REQUEST_ID).filter(|id| is_request_id(id)) {
        tracing::Span::current().record("forwarded_id", id);
    }
    parts.extensions.insert(Forwarded { by: peer.host });
    if let Some(auth) = auth {
        parts.extensions.insert(auth);
    }
    if let Some(agent) = agent {
        parts.extensions.insert(agent);
    }
    parts.extensions.insert(ForwardedNetwork(network));
    Ok(())
}
