//! The routes a cell forwards, and what each forward says and may carry (docs/guidelines/cells.md C2, C7, C8, C12; docs/guidelines/delivery.md D9; ARCHITECTURE.md §7).
//!
//! Anything not here is served locally, whatever its address says.
//!
//! The rule for a row:
//! - An operation gets a row when what it names, in its path, in a header,
//!   in a bearer or in a code a person types, can be homed on another cell
//!   and only that cell can answer. An operation that only ever concerns
//!   the caller's own cell (its own devices, mailbox, registration) gets
//!   none, and the task that builds it says so in one sentence.
//! - The row is added in the commit that builds the operation: the method
//!   and the path template exactly as the operation's `#[utoipa::path]`
//!   has them, and the `Target` that finds the home. `layer` and `proxy`
//!   change only for a new kind of `Target`. A row makes the route one a
//!   peer may forward to this cell (C8), and nothing else does.
//! - `states_device` is true only where the home must know the device: a
//!   read by signature, a pairing answer, a link offer. Everywhere else a
//!   signature is not authenticated and not passed on, so a home never
//!   learns which device sent into a group (D9). The statement names the
//!   device and never its account: `identity=` is stated only on a handle
//!   write, which is no row, and on an engagement's join, whose seat may be
//!   for one account (`statement::states_account`). A per-account limit
//!   on the home of a stated device is keyed `"{by}/{device_id}"`.
//! - `cap` bounds the body before it is buffered: what the home would
//!   take, so a larger one is 413 here and never sent.
//! - `charge` is the operation's own per-account and per-network limit,
//!   charged here before the forward where the home cannot see the account.
//! - The handler takes its caller through an extractor that reads
//!   `ForwardedAuth` first (`Device`, `Caller`), never through
//!   `authenticate_device`. An extractor for another scheme is not a
//!   statement about a device: its proof is passed through and checked by
//!   the home, as a delivery token is, so its header joins `COPIED`.
//! - A handler that charges a per-network class takes its network from
//!   `api::delivery::network`, which answers the stated network for a
//!   forwarded request; it builds no key of its own.
//! - A header the home needs joins `COPIED` in the same commit, and a
//!   header of the answer the client needs joins `RELAYED`. Nothing else
//!   is copied.
//! - The row has a two-cell test in the task that adds it, on
//!   `TestServer`, and the cells rules C5 to C11 hold for it.
//! - If the operation is one an agent may sign with its device key, the
//!   task adds the caller's kind to `Flare-Authenticated`; until then
//!   `proxy` refuses a signing agent.

use axum::http::Method;

use super::Target;

/// How large a forwarded body may be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cap {
    /// `FLARE_MAX_MESSAGE_BYTES`.
    Message,
    /// `FLARE_MAX_HANDSHAKE_BYTES`.
    Handshake,
    /// `MAX_BODY`.
    Body,
}

/// A limit the forwarding cell charges for the operation before it
/// forwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Charge {
    /// `PairingFind`, on the caller's account and network.
    PairingFind,
}

/// One route a cell forwards.
#[derive(Debug, Clone)]
pub struct Route {
    pub method: Method,
    pub path: &'static str,
    pub target: Target,
    /// Whether the forward states the device that signed.
    pub states_device: bool,
    pub cap: Cap,
    pub charge: Option<Charge>,
}

pub const ROUTES: &[Route] = &[
    Route {
        method: Method::POST,
        path: "/v1/groups/{group_id}/commits",
        target: Target::PathAddress("group_id"),
        states_device: false,
        cap: Cap::Handshake,
        charge: None,
    },
    Route {
        method: Method::POST,
        path: "/v1/groups/{group_id}/messages",
        target: Target::PathAddress("group_id"),
        states_device: false,
        cap: Cap::Message,
        charge: None,
    },
    Route {
        method: Method::POST,
        path: "/v1/key-packages/claim",
        target: Target::Bearer,
        states_device: false,
        cap: Cap::Body,
        charge: None,
    },
    Route {
        method: Method::GET,
        path: "/v1/link-windows/{window_id}",
        target: Target::PathAddress("window_id"),
        states_device: false,
        cap: Cap::Body,
        charge: None,
    },
    Route {
        method: Method::PUT,
        path: "/v1/link-windows/{window_id}/offer",
        target: Target::PathAddress("window_id"),
        states_device: true,
        cap: Cap::Body,
        charge: None,
    },
    Route {
        method: Method::GET,
        path: "/v1/pairings/codes/{code_selector}",
        target: Target::CellNumber("code_selector"),
        states_device: false,
        cap: Cap::Body,
        charge: Some(Charge::PairingFind),
    },
    Route {
        method: Method::PUT,
        path: "/v1/pairings/{pairing_id}/answer",
        target: Target::PathAddress("pairing_id"),
        states_device: true,
        cap: Cap::Body,
        charge: None,
    },
    Route {
        method: Method::GET,
        path: "/v1/pairings/{pairing_id}",
        target: Target::PathAddress("pairing_id"),
        states_device: false,
        cap: Cap::Body,
        charge: None,
    },
    Route {
        method: Method::POST,
        path: "/v1/blobs",
        target: Target::GroupHeader,
        states_device: false,
        cap: Cap::Body,
        charge: None,
    },
    Route {
        method: Method::HEAD,
        path: "/v1/uploads/{upload_id}",
        target: Target::PathAddress("upload_id"),
        states_device: false,
        cap: Cap::Body,
        charge: None,
    },
    Route {
        method: Method::PATCH,
        path: "/v1/uploads/{upload_id}",
        target: Target::PathAddress("upload_id"),
        states_device: false,
        cap: Cap::Body,
        charge: None,
    },
    Route {
        method: Method::DELETE,
        path: "/v1/uploads/{upload_id}",
        target: Target::PathAddress("upload_id"),
        states_device: false,
        cap: Cap::Body,
        charge: None,
    },
    Route {
        method: Method::GET,
        path: "/v1/blobs/{blob_id}",
        target: Target::PathAddress("blob_id"),
        states_device: true,
        cap: Cap::Body,
        charge: None,
    },
    // An engagement's bearer routes, by the token's host. Its signed
    // routes have no row: every member that signs them is on the room's
    // home (docs/guidelines/agents.md A6).
    Route {
        method: Method::GET,
        path: "/v1/engagements/{selector}",
        target: Target::Bearer,
        states_device: false,
        cap: Cap::Body,
        charge: None,
    },
    Route {
        method: Method::POST,
        path: "/v1/engagements/{selector}/decline",
        target: Target::Bearer,
        states_device: false,
        cap: Cap::Body,
        charge: None,
    },
    // The joiner's device and account are stated (`statement::
    // states_account`), and its cell records the member the home added.
    Route {
        method: Method::POST,
        path: "/v1/engagements/{selector}/join",
        target: Target::Bearer,
        states_device: true,
        cap: Cap::Handshake,
        charge: None,
    },
];

/// The row of `route` for `method`; a `HEAD` with no row of its own is the
/// `GET` of its path.
pub fn row(method: &Method, route: &str) -> Option<&'static Route> {
    let find = |method: &Method| {
        ROUTES
            .iter()
            .find(|row| row.method == *method && row.path == route)
    };
    find(method).or_else(|| (method == Method::HEAD).then(|| find(&Method::GET))?)
}
