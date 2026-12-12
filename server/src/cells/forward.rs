//! Forwarding (docs/guidelines/cells.md C2, C5, C7, C8; docs/guidelines/delivery.md D9).
//!
//! A client talks only to its own cell. When a request names something
//! homed on another cell of the server, and its route is in `ROUTES`, this
//! cell charges the client's network for the forward, states what the row
//! says the home needs and from which network, and proxies the request
//! there with its own signature. The home judges everything that belongs to
//! it: a delivery token, a contact token, a window. A statement from a peer
//! is taken only behind its cell signature, only on a route a cell forwards
//! to this one and only about a device homed on the signer; a client's
//! statement headers are removed. A server of one cell skips all of it.

pub mod routes;
pub mod statement;
mod target;

use std::io;
use std::time::Duration;

use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{MatchedPath, Request, State};
use axum::http::{HeaderMap, HeaderName, Method, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use tokio_stream::StreamExt;

use self::routes::{Cap, Charge, row};
use self::statement::{AGENT, AUTHENTICATED, FORWARDED_BY, NETWORK, REQUEST_ID, inbound};
use self::target::{Home, agent_refs, home};
use crate::address::DeviceId;
use crate::api::delivery::{Peer, network};
use crate::auth::extract::{Device, authenticate_device, bearer};
use crate::auth::signature::SIGNATURE_INPUT;
use crate::auth::tokens::{b64, split_agent_token};
use crate::blobs::idle_limited;
use crate::cells::header_value as value;
use crate::cells::peers::PEER_WITHIN;
use crate::error::{ApiError, ApiResult};
use crate::obs::RequestId;
use crate::ratelimit::Class;
use crate::refusal;
use crate::service::blob_read::PIECE_WAIT;
use crate::service::pairing::charge_find;
use crate::state::AppState;
use crate::{Deadline, MAX_BODY};

pub use self::routes::ROUTES;

/// How the home of what a route names is found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// The host of the address in this path parameter.
    PathAddress(&'static str),
    /// The host of the bearer token `selector@host/secret` in
    /// `Authorization`: a contact token or an engagement's.
    Bearer,
    /// The cell whose number is the first digit of this path parameter.
    CellNumber(&'static str),
    /// The host of the group the one `Flare-Group` header names.
    GroupHeader,
}

/// The device a verified peer says it authenticated. Its account is stated
/// only on a handle write, where the directory checks it is the peer's.
#[derive(Debug, Clone)]
pub struct ForwardedAuth {
    pub device_id: DeviceId,
    pub identity_key: Option<[u8; 32]>,
}

/// The peer that forwarded the request.
#[derive(Debug, Clone)]
pub struct Forwarded {
    pub by: String,
}

/// The client's network, as the forwarding peer keyed it.
#[derive(Debug, Clone)]
pub struct ForwardedNetwork(pub String);

/// How long a relayed answer may send nothing: what the home waits for an
/// upload's next piece in a pipelined read, and five seconds more, so the
/// relay never cuts a read the home would continue.
pub const RELAY_IDLE: Duration = PIECE_WAIT.saturating_add(Duration::from_secs(5));

/// `Prefer`: a request that holds itself open (RFC 7240).
const PREFER: HeaderName = HeaderName::from_static("prefer");

/// The request headers the home needs. Never a signature, a digest or an
/// address: `PeerClient` writes its own, and the network is stated.
const COPIED: [HeaderName; 10] = [
    header::CONTENT_TYPE,
    header::AUTHORIZATION,
    HeaderName::from_static("idempotency-key"),
    PREFER,
    header::RANGE,
    HeaderName::from_static("flare-pairing-claim"),
    HeaderName::from_static("flare-group"),
    HeaderName::from_static("upload-length"),
    HeaderName::from_static("upload-offset"),
    HeaderName::from_static("upload-complete"),
];

/// The answer headers the client needs. Never the peer's `Flare-Nonce`:
/// it is bound to this cell's host.
const RELAYED: [HeaderName; 8] = [
    header::CONTENT_TYPE,
    header::CONTENT_LENGTH,
    header::CONTENT_RANGE,
    header::ACCEPT_RANGES,
    header::LOCATION,
    HeaderName::from_static("upload-offset"),
    HeaderName::from_static("upload-complete"),
    header::RETRY_AFTER,
];

/// The layer: inbound, it verifies a peer's statement or removes a
/// client's; outbound, it proxies a request in `ROUTES` whose home is a
/// peer.
pub async fn layer(
    State(app): State<AppState>,
    matched: Option<MatchedPath>,
    request: Request,
    next: Next,
) -> Response {
    if app.peers.is_empty() {
        return next.run(request).await;
    }
    let route = matched.as_ref().map(MatchedPath::as_str);
    let (mut parts, body) = request.into_parts();
    if parts.headers.contains_key(FORWARDED_BY) {
        return match inbound(&app, route, &mut parts).await {
            Ok(()) => next.run(Request::from_parts(parts, body)).await,
            Err(error) => error.into_response(),
        };
    }
    statement::strip(&mut parts.headers);
    let target = route.and_then(|route| row(&parts.method, route).map(|row| row.target));
    let home = match target {
        Some(target) => home(&app, &mut parts, target).await,
        None => Home::Unnamed,
    };
    let request = Request::from_parts(parts, body);
    match home {
        Home::Peer(host) => proxy(&app, &host, request).await,
        Home::Nowhere => ApiError::NotFound(refusal::NO_HOME_CELL).into_response(),
        Home::Here | Home::Unnamed => next.run(request).await,
    }
}

/// Sends `request` to the peer `host` and relays its answer. A signed
/// request is authenticated here only where its row states the device or
/// charges its account (C7). The statement says what the row needs, from
/// which network and under which request id.
pub async fn proxy(app: &AppState, host: &str, request: Request) -> Response {
    match forward(app, host, request).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

/// The statement about a person's device, with its account when `account`;
/// an agent's signature is not forwarded.
fn statement_of(device: &Device, account: bool) -> ApiResult<ForwardedAuth> {
    device.person()?;
    Ok(ForwardedAuth {
        device_id: device.device_id.clone(),
        identity_key: account.then_some(device.identity_key),
    })
}

async fn forward(app: &AppState, host: &str, request: Request) -> ApiResult<Response> {
    let (mut parts, body) = request.into_parts();
    // Before anything is read or sent: a forward costs a peer work, so the
    // client's network pays for it here.
    let network = network(app, &parts.headers, Peer::of(app, &parts));
    app.limiter
        .check(Class::Forward, &network, app.clock.now())?;
    let route = parts.extensions.get::<MatchedPath>().cloned();
    let route = route.as_ref().map(MatchedPath::as_str);
    let row = route.and_then(|route| row(&parts.method, route));
    let account = statement::states_account(&parts.method, route);
    let joins = statement::engagement_join(&parts.method, route);
    let states = account || row.is_some_and(|row| row.states_device);
    let charge = row.and_then(|row| row.charge);
    // A signature is authenticated only where the home is told its device
    // or this cell charges its account; elsewhere it is dropped unread, so
    // a group's home never learns which device sent into it (D9).
    let signed = parts.headers.contains_key(SIGNATURE_INPUT);
    let device = match charge.is_some() || states && signed {
        true => Some(authenticate_device(app, &mut parts).await?),
        false => None,
    };
    if let (Some(Charge::PairingFind), Some(device)) = (charge, &device) {
        device.person()?;
        charge_find(app, &b64(&device.identity_key), &network)?;
    }
    let stated = match device.as_ref().filter(|_| states) {
        Some(device) => Some(statement_of(device, account)?),
        None => None,
    };
    // An agent's token never leaves its cell: this cell checks it and its
    // rate, and states the agent and the references the group welcomed it
    // under; the home checks those against its own rows (A1, A6).
    let agent_bearer = bearer(&parts.headers).filter(|text| split_agent_token(text).is_some());
    let agent = match agent_bearer.map(str::to_owned) {
        Some(bearer) => {
            let agent_id = crate::service::agents::authorize(app, &bearer, None).await?;
            let refs = agent_refs(app, &mut parts, &agent_id).await?;
            Some(statement::agent(&agent_id, &refs))
        }
        None => None,
    };
    let mut headers = HeaderMap::new();
    for name in &COPIED {
        if agent.is_some() && name == header::AUTHORIZATION {
            continue;
        }
        for value in parts.headers.get_all(name) {
            headers.append(name.clone(), value.clone());
        }
    }
    headers.insert(FORWARDED_BY, value(&app.config.cell_host)?);
    if let Some(auth) = &stated {
        headers.insert(AUTHENTICATED, value(&statement::authenticated(auth))?);
    }
    if let Some(agent) = &agent {
        headers.insert(AGENT, value(agent)?);
    }
    let stated_network = statement::network_for(&app.peer_client, host, &network);
    headers.insert(NETWORK, value(&stated_network)?);
    if let Some(RequestId(id)) = parts.extensions.get::<RequestId>() {
        headers.insert(REQUEST_ID, value(id)?);
    }
    // An upload's piece is passed on as it arrives: nothing signs it on
    // either cell, and the home ends one that stalls. Every other body is
    // held whole as the home will, up to what the home takes on its route,
    // and its answer's head is waited for until a second before this
    // cell's own deadline: a slow body and a silent home are 503, not 408.
    let mut sent_body = None;
    let (outgoing, head_within) = if parts.method == Method::PATCH {
        let stream = reqwest::Body::wrap_stream(body.into_data_stream());
        (Outgoing::Stream(stream), None)
    } else {
        let limit = match row.map(|row| row.cap) {
            Some(Cap::Message) => app.config.max_message_bytes,
            Some(Cap::Handshake) => app.config.max_handshake_bytes,
            Some(Cap::Body) | None => MAX_BODY,
        };
        let bytes = to_bytes(body, limit).await;
        let bytes = bytes.map_err(|_| ApiError::TooLarge(refusal::BODY_TOO_LARGE))?;
        sent_body = joins.then(|| bytes.clone());
        let left = parts.extensions.get::<Deadline>().map(|Deadline(end)| {
            let left = end.saturating_duration_since(tokio::time::Instant::now());
            left.saturating_sub(Duration::from_secs(1))
        });
        let within = left.map_or(PEER_WITHIN, |left| left.min(PEER_WITHIN));
        (Outgoing::Whole(bytes), Some(within))
    };
    let path = parts.uri.path_and_query().map_or("/", |path| path.as_str());
    let method = parts.method.clone();
    let sent = app
        .peer_client
        .send_stream(host, method, path, headers, outgoing, head_within);
    // A held request ends at a stop, not 25 seconds later on the peer.
    let answer = if parts.headers.contains_key(PREFER) {
        tokio::select! {
            answer = sent => answer?,
            () = app.closing.begun() => {
                return Err(ApiError::Unavailable(refusal::CELL_STOPPING));
            }
        }
    } else {
        sent.await?
    };
    let mut back = Response::builder().status(answer.status());
    for name in &RELAYED {
        for value in answer.headers().get_all(name) {
            back = back.header(name, value);
        }
    }
    // A seat the home gave this cell's device: what it hands here under
    // the joiner's reference must reach the device's mailbox.
    if let (Some(device), Some(sent)) = (&device, sent_body)
        && answer.status() == reqwest::StatusCode::CREATED
    {
        let unreachable = |_| ApiError::Unavailable(refusal::PEER_UNREACHABLE);
        let answered = answer.bytes().await.map_err(unreachable)?;
        crate::service::engagements::joined_elsewhere(app, device, &sent, &answered).await?;
        return back
            .body(Body::from(answered))
            .map_err(|_| ApiError::Internal("relayed answer"));
    }
    let stream = answer
        .bytes_stream()
        .map(|chunk| chunk.map_err(io::Error::other));
    let body = Body::from_stream(idle_limited(Box::pin(stream), RELAY_IDLE));
    back.body(body)
        .map_err(|_| ApiError::Internal("relayed answer"))
}

/// The body of a request `PeerClient::send_stream` sends.
pub enum Outgoing {
    /// Held whole and sent with its digest, as `send` sends one.
    Whole(Bytes),
    /// Passed on as it arrives, signed without a body and with no digest.
    Stream(reqwest::Body),
}
