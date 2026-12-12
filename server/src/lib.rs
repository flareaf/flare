//! flare-server as a library (ARCHITECTURE.md §1, §5): the HTTP API and the
//! serving of it live here, so the binary, the tests and the documentation
//! generator share one definition.

pub mod address;
pub mod api;
pub mod auth;
pub mod blobs;
pub mod cell_key;
pub mod cells;
pub mod config;
mod delivery_metrics;
pub mod error;
pub mod keylog;
pub mod obs;
pub mod push;
pub mod ratelimit;
pub mod refusal;
pub mod service;
pub mod stalled;
pub mod state;
pub mod store;
pub mod sweeper;
pub mod turn;
pub mod waiters;

use std::net::SocketAddr;
use std::time::Duration;

use axum::extract::{DefaultBodyLimit, Request};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};

use crate::api::problem::problems;
use crate::error::ApiError;

/// How long a request may take to be answered, the reading of it included:
/// a body that stalls holds memory for this long and no longer. A followed
/// stream is answered when its first byte can go, so it is not cut, and a
/// held request waits 25 seconds at most. A piece of an upload is not held
/// to it: it must instead move at least 64 KiB per 60-second window.
pub const ANSWER_WITHIN: Duration = Duration::from_secs(30);

/// The largest body the server holds whole: a body an extractor reads, and
/// any body a digest covers. It is one number, so a request that fits on
/// its own cell fits when another cell signs and forwards it. A piece of an
/// upload is the one body that is neither held whole nor bounded by it: it
/// is streamed to a file and bounded by the upload's declared length.
pub const MAX_BODY: usize = 2 << 20;

/// The delivery API, ready to serve. The binary and every test turn state
/// into a service through this one function. Its layers, from the outside
/// in: `obs::request_id` gives every request an id, logs it with its status
/// and sends the id back (docs/guidelines/observability.md O4);
/// `auth::nonce::give` answers a request a device's or a cell's signature
/// proved with its next nonce, whatever the answer;
/// `problems` makes every refusal a problem body; `deadline` answers in
/// time or refuses;
/// `auth::digest::check` checks a body against its digest before any
/// handler sees it (docs/guidelines/keys.md K1); `agent_switch::layer`
/// refuses pairings and renewals on a cell with `FLARE_AGENTS` off before
/// any of them is forwarded (docs/guidelines/agents.md A7);
/// `cells::forward::layer` verifies a peer's statement or removes a
/// client's, and proxies a request whose home is another cell there
/// (docs/guidelines/cells.md C7, C8), on a body already checked and within
/// the deadline; `cells::directory::gate` sends what only the directory
/// answers there, from a cell that is not it (C6); `DefaultBodyLimit`
/// bounds what an extractor reads. The pieces of
/// an upload (`PATCH /v1/uploads/{upload_id}`) are merged in under the
/// outer three only, with `cells::forward::layer` of their own: a piece is
/// streamed to a file and may take longer than the deadline, nothing on it
/// is signed, it ends itself when it stalls (docs/guidelines/delivery.md
/// D12), and its upload may be on another cell. An unknown path, and a
/// method that path does not have, are answered there too; neither reads a
/// body. A layer a later task adds goes inside `problems`: `give` is
/// outside it because the 408 of `deadline` carries the next nonce too, and
/// `request_id` stays the last `.layer` call, so it sees every answer.
pub fn app(state: state::AppState) -> axum::Router {
    let forward = || middleware::from_fn_with_state(state.clone(), cells::forward::layer);
    api::delivery()
        .0
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            cells::directory::gate,
        ))
        .layer(forward())
        .layer(middleware::from_fn_with_state(
            state.clone(),
            api::delivery::agent_switch::layer,
        ))
        .layer(middleware::from_fn(auth::digest::check))
        .layer(middleware::from_fn(deadline))
        // After the six layers above, so none but its own forwarding
        // wraps it; before the three below, so what it refuses is a problem
        // like any other refusal and carries a request id.
        .merge(api::upload_pieces().layer(forward()))
        .layer(middleware::map_response(problems))
        .layer(middleware::from_fn(auth::nonce::give))
        .layer(middleware::from_fn(obs::request_id))
        .with_state(state)
}

/// When `deadline` answers 408, in the request's extensions: a forward
/// waits for its peer until a second before it (docs/guidelines/cells.md
/// C5).
#[derive(Debug, Clone, Copy)]
pub struct Deadline(pub tokio::time::Instant);

async fn deadline(mut request: Request, next: Next) -> Response {
    let end = tokio::time::Instant::now() + ANSWER_WITHIN;
    request.extensions_mut().insert(Deadline(end));
    match tokio::time::timeout_at(end, next.run(request)).await {
        Ok(response) => response,
        Err(_) => ApiError::Timeout(refusal::REQUEST_TIMEOUT).into_response(),
    }
}

/// Serves the delivery API on `listener` until `stop` resolves, with the
/// sweeper beside it and, on a server of several cells, the outbox's loop
/// (`cells::handoff::run`). Then no new connection is taken, every followed
/// stream ends (its reader connects again, to whatever serves next) and
/// the requests in flight finish. A connection that takes too little once
/// it is full is closed (`stalled`). Nothing here times how long a request's
/// head takes to arrive or how long a kept-alive connection idles: the
/// proxy in front of the cell does (D15; `deploy/Caddyfile` reads a head
/// within 10 seconds), and a cell is never served without it.
pub async fn serve(
    listener: tokio::net::TcpListener,
    state: state::AppState,
    stop: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    serve_with(listener, state, stop, stalled::STALLED_AFTER).await
}

/// `serve`, with the time a write may make no progress: a test gives it
/// less than a minute.
pub async fn serve_with(
    listener: tokio::net::TcpListener,
    state: state::AppState,
    stop: impl Future<Output = ()> + Send + 'static,
    stalled_after: Duration,
) -> std::io::Result<()> {
    // Recovery precedes accepting requests: starts cannot race this scan.
    service::blob_sweep::orphans(&state)
        .await
        .map_err(|_| std::io::Error::other("blob recovery failed"))?;
    let metrics = state.delivery_metrics.as_ref().and_then(|metrics| {
        let path = state.config.metrics_dir.clone()?;
        metrics.spawn(
            path,
            state.config.metrics_tier,
            state.config.cell_host.clone(),
            state.closing.clone(),
        )
    });
    let sweeper = sweeper::spawn(state.clone());
    let outbox =
        (!state.peers.is_empty()).then(|| tokio::spawn(cells::handoff::run(state.clone())));
    let stop_metrics = state.delivery_metrics.clone();
    let closing = state.closing.clone();
    let stop_closing = closing.clone();
    let stopped = async move {
        stop.await;
        if let Some(metrics) = stop_metrics {
            metrics.finish();
        }
        stop_closing.begin();
    };
    // With the peer's address: the limiter tells the proxy in front of
    // the cell from a client by it. axum gives a tapped listener's
    // connections their address as `ConnectInfo<SocketAddr>`, which is all
    // the tap is for.
    let service = app(state).into_make_service_with_connect_info::<SocketAddr>();
    let listener = stalled::StalledListener::new(listener, stalled_after);
    let listener = axum::serve::ListenerExt::tap_io(listener, |_| {});
    let served = axum::serve(listener, service)
        .with_graceful_shutdown(stopped)
        .await;
    closing.begin();
    sweeper.abort();
    if let Some(outbox) = outbox {
        outbox.abort();
    }
    if let Some(metrics) = metrics {
        let _ = metrics.await;
    }
    served
}
