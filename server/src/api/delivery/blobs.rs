//! Blobs (ARCHITECTURE.md D6, D10, §1, §7; docs/guidelines/delivery.md D11
//! to D13): attachments, encrypted on the device with a key that travels
//! inside a message. The server holds bytes and a size.

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use super::{Peer, network, public_read};
use crate::api::problem::{PROBLEM_JSON, Problem};
use crate::api::wire::{Opaque, PARTIAL_UPLOAD};
use crate::auth::extract::GroupSender;
use crate::blobs::Owner;
use crate::error::{ApiError, ApiResult};
use crate::refusal;
use crate::service;
use crate::state::AppState;

pub const TAG: &str = "Blobs";

const UPLOAD_OFFSET: HeaderName = HeaderName::from_static("upload-offset");
const UPLOAD_COMPLETE: HeaderName = HeaderName::from_static("upload-complete");
const UPLOAD_LENGTH: HeaderName = HeaderName::from_static("upload-length");

/// A started upload.
#[derive(Serialize, ToSchema)]
pub struct Upload {
    /// A secret: whoever holds it may continue or cancel the upload. Only
    /// the uploader ever has it.
    pub upload_id: String,
    /// What the finished blob will be fetched by. The sender puts it, with
    /// the key and a digest, inside the encrypted message.
    pub blob_id: String,
    /// RFC 3339. Finish the upload by then, or it is discarded. A finished
    /// blob is held until distinct member devices have read its last byte
    /// with their signatures, 30 days at most (30 days whatever is read, in
    /// keep mode).
    pub expires_at: String,
}

/// A header as a whole number, if it is one.
fn number(headers: &HeaderMap, name: &HeaderName) -> Option<u64> {
    headers.get(name)?.to_str().ok()?.trim().parse().ok()
}

/// Start an upload
///
/// Reserves a blob of a declared length. Uploading is authorised by the
/// delivery token of the group the file is for or by an agent's token, so
/// the server can meter a group or an agent without learning which member
/// sent a file.
#[utoipa::path(
    post,
    path = "/v1/blobs",
    tag = TAG,
    operation_id = "blob_start",
    params(
        ("Upload-Length" = u64, Header, description = "The size of the encrypted file, in bytes."),
        ("Upload-Complete" = String, Header, description = "`?0`: more bytes follow in later requests."),
        ("Flare-Group" = Option<String>, Header, description = "Required with a delivery or agent token: the group the file is for."),
    ),
    responses(
        (status = 201, description = "Send the bytes to `Location`.", body = Upload,
            headers(("Location" = String, description = "The upload resource: `/v1/uploads/{upload_id}`."))),
        (status = 403, description = "An agent's token is revoked, expired, or not for this group.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 413, description = "Over the server's attachment limit: 100 MiB unless it sets another.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 422, description = "`Upload-Length` is missing, is 0, or is not a Padmé length; or `Upload-Complete` is not `?0`.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 429, description = "Over the group's upload bytes (1 GiB at once and an hour), this network's (4 GiB at once, 2 GiB an hour), or the agent's rate, each start costing at least 8 MiB; or `group_blob_quota`: the group's blobs not yet ended would hold more than FLARE_GROUP_BLOB_BYTES (4 GiB unless set), and `Retry-After` is the seconds until its oldest one ends.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 503, description = "No room for blobs: an upload must leave FLARE_BLOB_MIN_FREE_BYTES free on upload and blob filesystems (2 GiB by default); or its staging file could not be created.", body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deliveryToken" = []), ("agentToken" = [])),
    extensions(("x-flare" = json!({"transport": "resumable-upload", "ring": 5, "status": "implied", "source": "ARCHITECTURE.md D10, §7"}))),
)]
pub async fn blob_start(
    State(app): State<AppState>,
    sender: GroupSender,
    peer: Peer,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let owner = Owner::Group(sender.current_group()?);
    let length = number(&headers, &UPLOAD_LENGTH)
        .ok_or(ApiError::Unprocessable(refusal::UPLOAD_LENGTH_INVALID))?;
    let more = headers.get(&UPLOAD_COMPLETE).map(HeaderValue::as_bytes);
    if more != Some(b"?0".as_slice()) {
        return Err(ApiError::Unprocessable(refusal::UPLOAD_COMPLETE_INVALID));
    }
    let network = network(&app, &headers, peer);
    let upload = service::blobs::start(&app, owner, length, &network).await?;
    let location = [(
        header::LOCATION,
        format!("/v1/uploads/{}", upload.upload_id),
    )];
    Ok((StatusCode::CREATED, location, Json(upload)).into_response())
}

/// Ask how much arrived
///
/// After a dropped connection: where to resume from. This is what lets
/// wireframe 9.3 say a failed send "resumes where it stopped".
/// `Upload-Complete: ?0` with the offset at the declared length means the
/// last step did not finish: send a piece of no bytes at that offset, and
/// the server finishes it.
#[utoipa::path(
    head,
    path = "/v1/uploads/{upload_id}",
    tag = TAG,
    operation_id = "upload_offset",
    params(("upload_id" = String, Path, description = "The upload's secret id.")),
    responses(
        (status = 204, description = "The offset so far.",
            headers(
                ("Upload-Offset" = u64, description = "Bytes the server holds."),
                ("Upload-Complete" = String, description = "`?1` once the blob is whole."),
            )),
        (status = 404, description = "No such upload.", body = Problem, content_type = PROBLEM_JSON),
        (status = 410, description = "The upload's 24-hour deadline or the blob's retention time passed.", body = Problem, content_type = PROBLEM_JSON),
        (status = 429, description = "Too many lookups, heads and probes from this network for now: 600 at once, then 36000 an hour.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(()),
    extensions(("x-flare" = json!({"transport": "resumable-upload", "ring": 5, "status": "implied", "source": "ARCHITECTURE.md D10"}))),
)]
pub async fn upload_offset(
    State(app): State<AppState>,
    Path(upload_id): Path<String>,
    peer: Peer,
    headers: HeaderMap,
) -> ApiResult<Response> {
    public_read(&app, &headers, peer)?;
    let (offset, complete) = service::blobs::offset(&app, &upload_id).await?;
    let complete = if complete { "?1" } else { "?0" };
    let headers = [
        (UPLOAD_OFFSET, offset.to_string()),
        (UPLOAD_COMPLETE, complete.to_owned()),
    ];
    Ok((StatusCode::NO_CONTENT, headers).into_response())
}

/// Send bytes
///
/// Appends at an offset. The upload is whole when the offset reaches the
/// declared length. A piece may be as large as what is left of the upload
/// and take as long as it needs: the body limit and the 30 seconds of
/// *Refusals and limits* do not apply to it. A piece moving less than 64 KiB
/// in 60 seconds ends with 408, keeping what arrived.
#[utoipa::path(
    patch,
    path = "/v1/uploads/{upload_id}",
    tag = TAG,
    operation_id = "upload_append",
    params(
        ("upload_id" = String, Path, description = "The upload's secret id."),
        ("Upload-Offset" = u64, Header, description = "Where these bytes start."),
        ("Upload-Complete" = String, Header, description = "`?1` on the last piece, as the resumable-upload draft has it. The server does not read it: the offset alone says when the upload is whole."),
    ),
    request_body(content = Opaque, content_type = PARTIAL_UPLOAD, description = "Encrypted bytes."),
    responses(
        (status = 204, description = "Stored.", headers(("Upload-Offset" = u64, description = "Bytes the server holds now."))),
        (status = 404, description = "No such upload.", body = Problem, content_type = PROBLEM_JSON),
        (status = 408, description = "Less than 64 KiB arrived in a 60-second window. What arrived is kept: ask for the offset and resume.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 409, description = "The offset does not match. Ask for the offset and resume.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 410, description = "The upload's 24-hour deadline or the blob's retention time passed.", body = Problem, content_type = PROBLEM_JSON),
        (status = 413, description = "The piece passes the declared length. None of it is kept.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 422, description = "`Upload-Offset` is missing, or the connection ended in the middle of the piece. What arrived is kept.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 429, description = "Over the network's public-read rate (600 at once, 36000 an hour), its 64 concurrent blob requests, or the owner's pieces (120 at once, 7200 an hour). Send larger pieces.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 503, description = "No room for blobs below the configured free-space floor; a staging or backend error; or the server is stopping. The upload is kept for retry.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(()),
    extensions(("x-flare" = json!({"transport": "resumable-upload", "ring": 5, "status": "implied", "source": "ARCHITECTURE.md D10"}))),
)]
pub async fn upload_append(
    State(app): State<AppState>,
    Path(upload_id): Path<String>,
    peer: Peer,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<Response> {
    public_read(&app, &headers, peer)?;
    let at = number(&headers, &UPLOAD_OFFSET)
        .ok_or(ApiError::Unprocessable(refusal::UPLOAD_OFFSET_MISSING))?;
    let network = network(&app, &headers, peer);
    let offset = service::blobs::append(&app, &upload_id, at, body, &network).await?;
    let offset = [(UPLOAD_OFFSET, offset.to_string())];
    Ok((StatusCode::NO_CONTENT, offset).into_response())
}

/// Cancel an upload
///
/// "Cancel" on a sending photo (wireframe 9.3).
#[utoipa::path(
    delete,
    path = "/v1/uploads/{upload_id}",
    tag = TAG,
    operation_id = "upload_cancel",
    params(("upload_id" = String, Path, description = "The upload's secret id.")),
    responses(
        (status = 204, description = "Discarded."),
        (status = 429, description = "Too many lookups, heads and probes from this network for now: 600 at once, then 36000 an hour.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(()),
    extensions(("x-flare" = json!({"transport": "resumable-upload", "ring": 5, "status": "implied", "source": "ARCHITECTURE.md D10"}))),
)]
pub async fn upload_cancel(
    State(app): State<AppState>,
    Path(upload_id): Path<String>,
    peer: Peer,
    headers: HeaderMap,
) -> ApiResult<StatusCode> {
    public_read(&app, &headers, peer)?;
    service::blobs::cancel(&app, &upload_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(blob_start))
        .routes(routes!(upload_offset, upload_cancel))
        .merge(super::blob_download::router())
}

/// The pieces of an upload: mounted by `app` outside the deadline, the
/// digest check and the body limit.
pub fn pieces() -> OpenApiRouter<AppState> {
    OpenApiRouter::new().routes(routes!(upload_append))
}
