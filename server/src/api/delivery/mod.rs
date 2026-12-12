//! The delivery service API (ARCHITECTURE.md §1, §5, §7): the server's own
//! endpoints. One submodule per tag; adding one is the file, its `mod` line,
//! its `.merge(...)` line and its entry in `tags(...)`. Every operation
//! carries an `x-flare` note (transport, ring, status, source) that
//! `annotate.rs` checks and prints.

pub mod accounts;
pub mod agent_ops;
pub mod agent_switch;
pub mod agents;
pub mod blob_download;
pub mod blobs;
pub mod cells;
pub mod contact;
pub mod devices;
pub mod engagements;
pub mod group_links;
pub mod groups;
pub mod key_log;
pub mod keys;
pub mod mailbox;
pub mod membership;
pub mod monitor;

use std::convert::Infallible;
use std::net::SocketAddr;

use axum::extract::{ConnectInfo, FromRequestParts};
use axum::http::header::CACHE_CONTROL;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue};
use axum::response::Response;
use utoipa::openapi::security::{ApiKey, ApiKeyValue, HttpAuthScheme, HttpBuilder, SecurityScheme};
use utoipa::{Modify, OpenApi};
use utoipa_axum::router::OpenApiRouter;

use crate::auth::tokens::b64;
use crate::cells::forward::statement::stated_network;
use crate::cells::forward::{Forwarded, ForwardedNetwork};
use crate::error::ApiResult;
use crate::ratelimit::Class;
use crate::state::AppState;

/// Where a request came from: the socket's peer, when the service was
/// served with it (a test that calls the router has none), and for a
/// request a verified peer forwarded, the network it stated (C8).
#[derive(Clone, Copy)]
pub struct Peer {
    addr: Option<SocketAddr>,
    /// The forwarding cell's number and the client's network as it keyed
    /// it.
    stated: Option<(u8, [u8; 32])>,
}

impl Peer {
    pub(crate) fn of(app: &AppState, parts: &Parts) -> Peer {
        let connected = parts.extensions.get::<ConnectInfo<SocketAddr>>();
        let by = parts.extensions.get::<Forwarded>();
        let by = by.and_then(|forwarded| app.peers.get(&forwarded.by));
        let network = parts.extensions.get::<ForwardedNetwork>();
        let network = network.and_then(|ForwardedNetwork(text)| stated_network(text));
        Peer {
            addr: connected.map(|ConnectInfo(addr)| *addr),
            stated: by.map(|by| by.number).zip(network),
        }
    }
}

impl FromRequestParts<AppState> for Peer {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, app: &AppState) -> Result<Self, Infallible> {
        Ok(Peer::of(app, parts))
    }
}

/// The limiter's key for the network a request came from: for a forwarded
/// request `<forwarding cell>/<stated key>`, so each client of another cell
/// is counted by its own network (decision 33).
pub(crate) fn network(app: &AppState, headers: &HeaderMap, peer: Peer) -> String {
    let stated = peer.stated.and_then(|(number, key)| {
        let by = app.peers.by_number(number)?;
        Some(format!("{}/{}", by.host, b64(&key)))
    });
    stated.unwrap_or_else(|| app.limiter.network_key(headers, peer.addr))
}

/// Charges a public call (lookups, heads, monitor, unsigned upload calls
/// and every blob download before its proof) to the caller's network.
pub(crate) fn public_read(app: &AppState, headers: &HeaderMap, peer: Peer) -> ApiResult<()> {
    let network = network(app, headers, peer);
    app.limiter
        .check(Class::PublicRead, &network, app.clock.now())
}

const DESCRIPTION: &str = "\
The Flare delivery service: a postman, not a participant. It stores and
forwards ciphertext to device mailboxes and holds public keys
(ARCHITECTURE.md §1). It never holds a message, an attachment key, a
contact list, a group name, a member list or an agent's keys, so nothing
in this document carries one.

Every operation is built except the ones whose standing is *Proposed, not
decided* in the table at the end: those answer `501` with a problem details
body until they are decided.

Every answer carries `X-Request-Id`, the id of this request in the cell's
log, which holds no address and no content
(docs/guidelines/observability.md). Quote it when reporting a fault.

## How a request proves itself

There is no account password, no session and no cookie (§5).

| Scheme | Who | What it proves |
|---|---|---|
| `deviceSignature` | a device or an agent | an RFC 9421 HTTP message signature by its own key, over a nonce from `POST /v1/auth/challenges` |
| `deliveryToken` | any member of one group | that the sender is in the group, without saying which member (§5) |
| `agentToken` | an agent | which agent is sending, so the server can scope, rate-limit and revoke it (§6) |
| `contactToken` | whoever holds an invite | that an account invited them to fetch its key packages (D4) |
| `engagementToken` | whoever holds an engagement link | the right to one seat in one room: fetch its sealed bundle, decline it, or take it (K13) |
| `cellSignature` | another cell of the same server | an RFC 9421 signature by that cell's key; it forwards a client's request or hands off ciphertext (D14) |
| none | anyone | link windows and the pieces of an upload are reached by an unguessable id |

## Addresses and cells

Every id in this document is an address, `local@host`, where the host is
the cell that is its home (ARCHITECTURE.md D13). A client only ever talks
to its own cell. That cell authenticates the device or agent, and when the
request names a group, account, pairing or window homed on another cell it
forwards the request with its own signature and a statement of whom it
authenticated. What belongs to the target (a delivery token, a contact
token, a window's id) is checked by the target's home. A server with one
cell forwards nothing.

## What does not go through these operations

| Action | Transport |
|---|---|
| Waking a phone | The server calls APNs (HTTP/2 provider API) or FCM (HTTP v1), or a UnifiedPush endpoint. The payload is the same for every message and holds no sender, conversation or text (§5). |
| Text, replies, reactions, media pointers, asks and answers, each person's consent to an agent, receipts, timers, profiles, group policy | MLS application messages, carried here as `message/mls` ciphertext. Their shapes are the *Message content* document. |
| A held send and its approval; an agent's per-chat switches; signing an app out; \"every device is told\"; a block; history for a new device | MLS messages between an agent and its sponsor, or between an account's own devices (§6, D12). |
| A call's offer, answer and ICE candidates | MLS messages in the conversation. Audio and video are WebRTC (ICE, with TURN over UDP, TCP or TLS on 443), keyed from the MLS group. |
| An agent's tools | MCP on the agent's machine, served by `flare mcp`; its `tools/list` describes each tool (ARCHITECTURE.md §6). |
";

#[derive(OpenApi)]
#[openapi(
    info(title = "Flare delivery service", version = "0.1.0", description = DESCRIPTION),
    tags(
        (name = accounts::TAG, description = "An account is an identity key; a device is a key it signed (D3, D5, D12)."),
        (name = keys::TAG, description = "Public material: key packages, handles, the key-transparency log (D1, D3, D11)."),
        (name = contact::TAG, description = "Invites and content-free requests: no stranger can put text in front of you (D4)."),
        (name = groups::TAG, description = "Opaque delivery groups: commits in order, messages fanned out, the sender unknown (§5)."),
        (name = mailbox::TAG, description = "Ciphertext queued per device, streamed and deleted on acknowledgement (§5)."),
        (name = blobs::TAG, description = "Encrypted attachments: resumable up, ranged down (D6, D10)."),
        (name = devices::TAG, description = "Linking windows, push registration and TURN credentials (D12, §5, ring 7)."),
        (name = engagements::TAG, description = "One seat in a room for whoever holds a link: opened by a member, fetched, declined or taken by the link's holder (K13, ring 4). Offered only where `GET /v1/cell` says `agents: true`."),
        (name = agents::TAG, description = "Pairing, renewal and revocation of agents (D8, §6). Pairing and renewal are offered only where `GET /v1/cell` says `agents: true`; listing and revoking always work."),
        (name = group_links::TAG, description = "Proposed: a link someone can ask to join a group through."),
        (name = cells::TAG, description = "How the cells of one server reach each other: describe, hand off, find a home (D13, D14, ring 8)."),
        (name = monitor::TAG, description = "The probe for uptime checks."),
    ),
    modifiers(&Security),
)]
struct Doc;

/// Registers the security schemes operations name in `security(...)`.
struct Security;

fn signature(description: &str) -> SecurityScheme {
    SecurityScheme::ApiKey(ApiKey::Header(ApiKeyValue::with_description(
        "Signature",
        description,
    )))
}

fn bearer(description: &str) -> SecurityScheme {
    SecurityScheme::Http(
        HttpBuilder::new()
            .scheme(HttpAuthScheme::Bearer)
            .description(Some(description))
            .build(),
    )
}

impl Modify for Security {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        let components = openapi.components.get_or_insert_default();
        components.add_security_scheme(
            "deviceSignature",
            signature(
                "RFC 9421 HTTP Message Signatures, Ed25519, by the device's or agent's own \
                 key, in one fixed shape. `Signature-Input` is `sig1=(\"@method\" \
                 \"@target-uri\" \"content-digest\");created=<unix seconds>;keyid=\"<device \
                 id>\";nonce=\"<nonce>\";alg=\"ed25519\"`, with exactly these parameters. \
                 `created` is within 60 seconds of the server's clock. A `nonce` signs \
                 one request and lasts 5 minutes: the answer to a request this scheme \
                 proved, a refusal included, and to a registration carries the device's \
                 next one in `Flare-Nonce`. A device asks `POST /v1/auth/challenges` only \
                 to register, or when it has kept none or the one it kept has ended. \
                 `@target-uri` is `https://`, this cell's host as the request names it, \
                 then the path and query; a signature that names another host is \
                 refused. A request without a body leaves `content-digest` out of the \
                 list; one with a body sends `Content-Digest: sha-256=:<base64>:` (RFC \
                 9530). The signed bytes and test vectors are in \
                 `contracts/signature.json`. A key the cell does not know yet has no id, \
                 and its `keyid` is the public key itself in base64url without padding: a \
                 device that registers (`POST /v1/accounts`, `POST /v1/devices`) signs \
                 with the device key in the credential it sends, and an agent's host that \
                 leaves its details (`PUT /v1/pairings/{pairing_id}/details`) signs with \
                 the agent's key, the `agent_key` of the body. The answer to the host's \
                 request carries no `Flare-Nonce`: no device exists yet for a nonce to \
                 belong to. There is no session cookie and no password.",
            ),
        );
        components.add_security_scheme(
            "deliveryToken",
            bearer(
                "A group's delivery token for the current epoch, derived by its members \
                 from the MLS group secret. It proves membership without saying which \
                 member is sending.",
            ),
        );
        components.add_security_scheme(
            "agentToken",
            bearer(
                "An agent's delivery token, `flare_<selector>_<secret>`. Valid for groups \
                 a commit added the agent to: sends, and uploads and reads of their files, \
                 at its rate, until it expires or is revoked.",
            ),
        );
        components.add_security_scheme(
            "contactToken",
            bearer(
                "A contact token from an invite link, a QR code or a request, sent as \
                 `Authorization: Bearer <selector>@<host>/<secret>`: the selector it was \
                 registered under, the cell it was registered on, and the secret half. \
                 The cell holds only the SHA-256 of the secret, so it cannot mint one.",
            ),
        );
        components.add_security_scheme(
            "engagementToken",
            bearer(
                "The token of an engagement link, sent as `Authorization: Bearer \
                 <selector>@<host>/<secret>`: the selector the cell minted, the cell \
                 that holds the invite, and the secret, 32 random bytes as base64url \
                 without padding. The cell holds only the SHA-256 of the secret's \
                 text. A wrong secret and an unknown selector are one 401; a proved \
                 secret of an invite that is no longer open is 410.",
            ),
        );
        components.add_security_scheme(
            "cellSignature",
            signature(
                "RFC 9421 HTTP Message Signatures by a cell's own key, listed in its \
                 server's `GET /v1/cell`. It proves which cell is forwarding or handing \
                 off. The cells of one server trust each other's statement of whom \
                 they authenticated. The `keyid` is the signing cell's host, the target \
                 is `https://<receiving cell's host>`, the covered components end with \
                 `flare-statement-digest`, the SHA-256 of the headers the request \
                 states, and the nonce is one the receiving cell gave: from `POST \
                 /v1/cells/nonces` (signed with no nonce), or the `Flare-Nonce` of its \
                 last answer. A refused signature is 403, never 401.",
            ),
        );
    }
}

/// Marks an answer, refusals included, as one no cache may keep: a signed
/// GET's answer is the signer's own, and its `Signature` is not the
/// `Authorization` that keeps caches apart (contact reach, self-reference).
pub(crate) async fn no_store(mut response: Response) -> Response {
    let value = HeaderValue::from_static("no-store");
    response.headers_mut().insert(CACHE_CONTROL, value);
    response
}

pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::with_openapi(Doc::openapi())
        .merge(accounts::router())
        .merge(keys::router())
        .merge(key_log::router())
        .merge(contact::router())
        .merge(groups::router())
        .merge(membership::router())
        .merge(mailbox::router())
        .merge(blobs::router())
        .merge(devices::router())
        .merge(agents::router())
        .merge(engagements::router())
        .merge(group_links::router())
        .merge(cells::router())
        .merge(monitor::router())
}
