//! The per-device mailbox (ARCHITECTURE.md §5; ThreeSix G1, G2, G6):
//! ciphertext queued for one device, read as a resumable stream and
//! deleted on acknowledgement.

use axum::Json;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{HeaderName, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use crate::api::problem::{PROBLEM_JSON, Problem};
use crate::api::wire::NDJSON;
use crate::auth::extract::Device;
use crate::error::ApiResult;
use crate::service;
use crate::service::stream::Reader;
use crate::state::AppState;

pub const TAG: &str = "Mailbox";

/// One line of the mailbox stream.
#[derive(Serialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MailboxLine {
    /// Something for this device.
    Item {
        /// The mailbox sequence number. Acknowledge through it.
        seq: u64,
        /// What the server knows it to be.
        kind: ItemKind,
        /// The delivery group it came through. `null` for a request.
        group_id: Option<String>,
        /// Base64url ciphertext.
        ciphertext: String,
    },
    /// Nothing new; the connection is alive.
    Ping,
    /// Items were deleted before this device read them, between the line
    /// before this one (or `since_seq`) and the line after it: a full
    /// mailbox gave up requests or messages, it kept only its newest 100
    /// requests, or 30 days passed. What came before it in the same answer
    /// stands, and one answer may carry more than one. It
    /// is also the first line when the mailbox has not reached `since_seq`
    /// (it was restored from its copy, or the number is another
    /// mailbox's); the stream then starts from the oldest item held.
    Reset,
    /// The mailbox is drained and `follow` was false. The stream closes.
    End,
}

/// What a mailbox item is, as far as the server can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    /// An MLS application message or proposal.
    Message,
    /// An MLS commit.
    Commit,
    /// An MLS Welcome: this device was added to a group.
    Welcome,
    /// A content-free request to connect.
    Request,
    /// The cell's own notice that a room's engagement invite was declined
    /// or expired: JSON `{"selector", "state"}` with `state` `declined` or
    /// `expired`, in the clear, and nothing else (docs/guidelines/keys.md
    /// K13).
    Seat,
}

/// An acknowledgement.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct Ack {
    /// Everything up to and including this sequence number is stored on
    /// the device. The server deletes it.
    pub through_seq: u64,
}

/// Read the mailbox
///
/// Everything queued for the calling device or agent, oldest first, then
/// new items as they arrive. The desktop app, the CLI and an agent host
/// keep it open; `messages_wait` is this stream behind a tool. A phone
/// woken by a push opens it with `follow=false`, drains it and closes,
/// which fits the seconds iOS gives a notification extension. Ciphertext
/// nobody collects is deleted after 30 days.
///
/// An item stays in the mailbox until it is acknowledged, and a read that
/// starts before it is sent it again. The stream can close with no `end`
/// line: the device was removed or its credential ended, a newer stream
/// took its place, the reader took no line for 60 seconds, the server is
/// stopping, or storage failed. A reader that sees the body close connects
/// again with the last `seq` it has.
///
/// A mailbox has four followed streams and two drains at most. Opening a
/// fifth followed stream ends the one opened first, and a third drain ends
/// the oldest drain. A client keeps one stream per device and closes it
/// before it opens the next: a body whose connection still holds it counts
/// against the mailbox's six until the connection lets it go, and a seventh
/// is answered 429.
///
/// A mailbox holds 64 MiB or 50,000 unacknowledged items at most. When a
/// new item takes it past either, its oldest requests to connect and then
/// its oldest messages are deleted unread, and a commit or a welcome only
/// when neither is left. A reader that had not reached them is told
/// `reset` before the next item it is given.
#[utoipa::path(
    get,
    path = "/v1/mailbox",
    tag = TAG,
    operation_id = "mailbox_read",
    params(
        ("since_seq" = Option<u64>, Query, description = "The last sequence number the device has: the stream resumes after it. Left out, it starts at the oldest item held."),
        ("follow" = Option<bool>, Query, description = "Stay open for new items. Default true."),
    ),
    responses(
        (status = 200, description = "One JSON value per line.", body = MailboxLine, content_type = NDJSON),
        (status = 429, description = "The mailbox has six bodies alive: close a connection, or wait for one that takes nothing to be closed.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "ndjson-stream", "ring": 2, "status": "decided", "source": "ARCHITECTURE.md §5"}))),
)]
pub async fn mailbox_read(
    State(app): State<AppState>,
    auth: Device,
    Query(params): Query<ReadParams>,
) -> ApiResult<Response> {
    let reader = Reader {
        device_id: auth.device_id,
        mailbox_id: auth.mailbox_id,
    };
    let now = app.clock.unix();
    app.store.device_seen(reader.device_id.clone(), now).await?;
    let follow = params.follow.unwrap_or(true);
    let lines = service::stream::open(app, reader, params.since_seq, follow)?;
    // A proxy that buffers a response would hold lines back; nginx and the
    // proxies that copy it read this header as "pass each line on".
    let headers = [
        (header::CONTENT_TYPE, NDJSON),
        (HeaderName::from_static("x-accel-buffering"), "no"),
    ];
    Ok((headers, Body::from_stream(lines)).into_response())
}

/// The query of `mailbox_read`. Its parameters are documented on the
/// operation.
#[derive(Deserialize)]
pub struct ReadParams {
    since_seq: Option<u64>,
    follow: Option<bool>,
}

/// Acknowledge
///
/// Deletes what the device has stored. The server keeps nothing it has
/// delivered.
#[utoipa::path(
    post,
    path = "/v1/mailbox/acks",
    tag = TAG,
    operation_id = "mailbox_ack",
    request_body = Ack,
    responses((status = 204, description = "Deleted.")),
    security(("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 2, "status": "decided", "source": "ARCHITECTURE.md §5"}))),
)]
pub async fn mailbox_ack(
    State(app): State<AppState>,
    auth: Device,
    Json(body): Json<Ack>,
) -> ApiResult<StatusCode> {
    service::mailbox::ack(&app, &auth, body.through_seq).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(mailbox_read))
        .routes(routes!(mailbox_ack))
}
