//! Blob reads (docs/guidelines/delivery.md D11 to D13): charge the public read before proving a token or a signature,
//! then return headers and the bounded body. Only distinct device-signed
//! reads advance retention.

use super::blobs::TAG;
use super::{Peer, network, public_read};
use crate::api::problem::{PROBLEM_JSON, Problem};
use crate::api::wire::{OCTETS, Opaque};
use crate::auth::extract::BlobReader;
use crate::cells::forward::Forwarded;
use crate::error::{ApiError, ApiResult};
use crate::service::blob_read::{self, Download, Reader};
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{FromRequestParts, Path, Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use utoipa_axum::{router::OpenApiRouter, routes};

/// Download a blob
///
/// A member reads the blob whole or by range, including while it uploads.
/// Prove membership with the group's current token, an agent token for the
/// group, or a member device's signature (also before learning the current
/// token). Only a device-signed read counts toward relay deletion, once per
/// device and only when its final byte leaves the response body. Token
/// reads never count. Resumes and repeated tail ranges do not count twice.
/// A blob is held for 30 days at most, as undelivered ciphertext is, and 30
/// days whoever reads it when the server keeps files. An expired id stays
/// 410 for 30 days, without its group or size.
#[utoipa::path(
    get, path = "/v1/blobs/{blob_id}", tag = TAG, operation_id = "blob_download",
    params(
        ("blob_id" = String, Path, description = "The blob."),
        ("Range" = Option<String>, Header, description = "One RFC 9110 byte range."),
        ("Flare-Group" = Option<String>, Header, description = "Required with a delivery or agent token: the group the blob belongs to."),
    ),
    responses(
        (status = 200, description = "The whole blob.", body = Opaque, content_type = OCTETS),
        (status = 206, description = "The requested range.", body = Opaque, content_type = OCTETS),
        (status = 403, description = "An agent's token is revoked, expired, or not for this group.", body = Problem, content_type = PROBLEM_JSON),
        (status = 404, description = "Unknown, not this group's, or the device is not a member.", body = Problem, content_type = PROBLEM_JSON),
        (status = 410, description = "Distinct member devices read it, or its time passed. Gone rows retain only their id and end.", body = Problem, content_type = PROBLEM_JSON),
        (status = 416, description = "The range starts at or past the end.", body = Problem, content_type = PROBLEM_JSON, headers(("Content-Range" = String, description = "`bytes */<size>`."))),
        (status = 429, description = "Over the network's public-read rate (600 at once, 36000 an hour), its read bytes (1 GiB at once, 10 GiB an hour, charged in KiB and refunded for bytes not served), or its 64 concurrent blob requests; or an agent's own rate.", body = Problem, content_type = PROBLEM_JSON),
        (status = 503, description = "The blob store or staging file could not be read.", body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deliveryToken" = []), ("agentToken" = []), ("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "range-download", "ring": 5, "status": "implied", "source": "ARCHITECTURE.md D10, §7"}))),
)]
pub async fn blob_download(
    State(app): State<AppState>,
    Path(blob_id): Path<String>,
    peer: Peer,
    request: Request,
) -> ApiResult<Response> {
    let (mut parts, _) = request.into_parts();
    public_read(&app, &parts.headers, peer)?;
    let network = network(&app, &parts.headers, peer);
    let reader = match BlobReader::from_request_parts(&mut parts, &app).await? {
        BlobReader::Token(sender) => Reader::Group(sender.current_group()?),
        BlobReader::Device(device) => Reader::Device {
            mailbox_id: device.mailbox_id,
            device_id: device.device_id,
            from: parts.extensions.get::<Forwarded>().map(|by| by.by.clone()),
        },
    };
    let range = parts
        .headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok());
    let head = parts.method == Method::HEAD;
    let read = blob_read::download(&app, reader, &network, &blob_id, range, head).await?;
    let (size, range, body) = match read {
        Download::Unsatisfiable(size) => {
            let range = [(header::CONTENT_RANGE, format!("bytes */{size}"))];
            return Ok((StatusCode::RANGE_NOT_SATISFIABLE, range).into_response());
        }
        Download::Served { size, range, body } => (size, range, body),
    };
    let status = range.map_or(StatusCode::OK, |_| StatusCode::PARTIAL_CONTENT);
    let length = range.map_or(size, |(start, end)| end + 1 - start);
    let mut response = (status, body.map_or_else(Body::empty, Body::from_stream)).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(OCTETS));
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Some((start, end)) = range {
        let value = HeaderValue::from_str(&format!("bytes {start}-{end}/{size}"));
        headers.insert(
            header::CONTENT_RANGE,
            value.map_err(|_| ApiError::Internal("range"))?,
        );
    }
    Ok(response)
}

pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new().routes(routes!(blob_download))
}
