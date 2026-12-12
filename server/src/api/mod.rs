//! The HTTP API (ARCHITECTURE.md §5, §7): the delivery service's handlers
//! are the implementation and their annotations are the reference; the
//! message content is a document only. An agent's tools are `flare mcp`'s
//! (ARCHITECTURE.md §6).

pub mod annotate;
pub mod content;
pub mod delivery;
pub mod docs;
pub mod problem;
pub mod refusals;
pub mod wire;

use utoipa::OpenApi as _;
use utoipa::openapi::OpenApi;

use crate::state::AppState;

/// The delivery service: the server's own API, as a router and its document.
/// The router holds every operation but the pieces of an upload, which
/// `app` mounts apart (`upload_pieces`); the document holds all of them.
pub fn delivery() -> (axum::Router<AppState>, OpenApi) {
    let (router, mut document) = delivery::router().split_for_parts();
    document.merge(delivery::blobs::pieces().into_openapi());
    delivery::contact::reach::close_update_branches(&mut document);
    (router, document)
}

/// `PATCH /v1/uploads/{upload_id}`: the one route served outside the
/// deadline, the digest check and the body limit.
pub fn upload_pieces() -> axum::Router<AppState> {
    delivery::blobs::pieces().split_for_parts().0
}

/// Message content: schemas only, because the server never sees it.
pub fn content() -> OpenApi {
    content::Doc::openapi()
}
