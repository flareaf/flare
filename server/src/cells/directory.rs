//! The directory cell: homes, handles and the key log have one writer (docs/guidelines/cells.md C2, C6).
//!
//! The cell `FLARE_DIRECTORY` names records every account's home and
//! appends its key-log leaf, writes handles and signs the log's heads.
//! Another cell tells it of each account it makes before it makes it, and
//! sends what only the directory answers to `to_directory`.

use axum::body::Bytes;
use axum::extract::{MatchedPath, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;

use crate::auth::tokens::{b64, unb64};
use crate::cells::forward::{self, statement};
use crate::cells::header_value;
use crate::cells::peers::{ANSWER_CAP, read_capped};
use crate::config::Config;
use crate::error::{ApiError, ApiResult};
use crate::keylog::log::account_leaf;
use crate::refusal;
use crate::service::handles;
use crate::state::AppState;
use crate::store::homes::HomeInsert;

/// What a cell answers when the directory it needs does not answer.
const SILENT: ApiError = ApiError::Unavailable(refusal::DIRECTORY_UNAVAILABLE);

/// Whether this cell is its server's directory.
pub fn is_directory(config: &Config) -> bool {
    config.directory == config.cell_host
}

/// Records that the account with `identity_key` lives on `home`, and
/// appends its key-log leaf when the home is new. Only the directory
/// writes homes (C6).
pub async fn record_home(app: &AppState, identity_key: [u8; 32], home: String) -> ApiResult<()> {
    if !is_directory(&app.config) {
        return Err(ApiError::Forbidden(refusal::NOT_THE_DIRECTORY));
    }
    let leaf = account_leaf(app, identity_key)?;
    let now = app.clock.unix();
    match app.store.home_record(identity_key, home, leaf, now).await? {
        HomeInsert::Inserted | HomeInsert::Same => Ok(()),
        HomeInsert::Other => Err(ApiError::Conflict(refusal::ACCOUNT_ON_ANOTHER_CELL)),
    }
}

/// The cell the account with `identity_key` lives on, as the directory
/// records it.
pub async fn find_home(app: &AppState, identity_key: [u8; 32]) -> ApiResult<String> {
    if !is_directory(&app.config) {
        return Err(ApiError::Forbidden(refusal::NOT_THE_DIRECTORY));
    }
    let home = app.store.home_get(identity_key).await?;
    home.ok_or(ApiError::NotFound(refusal::NO_SUCH_ACCOUNT))
}

/// Tells the directory that the account with `identity_key` lives on this
/// cell, before the account is made here: a home recorded for an account
/// that then failed to be made is harmless, and its retry finds it.
pub async fn announce_home(app: &AppState, identity_key: [u8; 32]) -> ApiResult<()> {
    let path = format!("/v1/cells/homes/{}", b64(&identity_key));
    let body = serde_json::to_vec(&serde_json::json!({"home": app.config.cell_host}))
        .map_err(|_| ApiError::Internal("home body"))?;
    let mut headers = HeaderMap::new();
    let json = HeaderValue::from_static("application/json");
    headers.insert(header::CONTENT_TYPE, json);
    let sent = app.peer_client.send(
        &app.config.directory,
        Method::PUT,
        &path,
        headers,
        Bytes::from(body),
    );
    match sent.await?.status() {
        StatusCode::NO_CONTENT => Ok(()),
        StatusCode::CONFLICT => Err(ApiError::Conflict(refusal::ACCOUNT_ON_ANOTHER_CELL)),
        _ => Err(SILENT),
    }
}

/// Whether a route is one only the directory answers: the handles and the
/// key log. A `HEAD` is the `GET` of its path, as axum routes it.
pub(crate) fn directory_route(method: &Method, route: &str) -> bool {
    let get = method == Method::GET || method == Method::HEAD;
    match route {
        "/v1/handles/{handle}" => get || method == Method::PUT || method == Method::DELETE,
        "/v1/key-log/head" => get,
        "/v1/key-log/leaves" => get,
        "/v1/key-log/accounts/{identity_key}" => get,
        _ => false,
    }
}

/// The layer: on a cell that is not the directory, a request only the
/// directory answers goes to `to_directory`; every other passes.
pub async fn gate(State(app): State<AppState>, request: Request, next: Next) -> Response {
    let route = request.extensions().get::<MatchedPath>();
    let ours = route.is_none_or(|route| !directory_route(request.method(), route.as_str()));
    if ours || is_directory(&app.config) {
        return next.run(request).await;
    }
    to_directory(&app, request).await
}

/// What the directory answers, for a cell that is not it: the request,
/// forwarded there (C7).
pub async fn to_directory(app: &AppState, request: Request) -> Response {
    forward::proxy(app, &app.config.directory, request).await
}

/// The identity key behind `handle` and the cell its account lives on, as
/// the directory's settled head has them (K6); `None` for a handle nobody
/// holds. Elsewhere than on the directory it is asked, with the caller's
/// `network` stated as a forward states it.
pub async fn lookup_handle(
    app: &AppState,
    handle: String,
    network: &str,
) -> ApiResult<Option<([u8; 32], String)>> {
    if !handles::valid(&handle) {
        return Ok(None);
    }
    if is_directory(&app.config) {
        return match handles::lookup(app, handle, None).await {
            Ok(record) => Ok(Some((key(&record.identity_key)?, record.home))),
            Err(ApiError::NotFound(_)) => Ok(None),
            Err(other) => Err(other),
        };
    }
    let directory = &app.config.directory;
    let mut headers = HeaderMap::new();
    headers.insert(
        statement::FORWARDED_BY,
        header_value(&app.config.cell_host)?,
    );
    let stated = statement::network_for(&app.peer_client, directory, network);
    headers.insert(statement::NETWORK, header_value(&stated)?);
    let path = format!("/v1/handles/{handle}");
    let sent = app
        .peer_client
        .send(directory, Method::GET, &path, headers, Bytes::new());
    let response = sent.await?;
    match response.status() {
        StatusCode::OK => {}
        StatusCode::NOT_FOUND => return Ok(None),
        // The directory's limit is the caller's: its wait, not a 503.
        StatusCode::TOO_MANY_REQUESTS => {
            let retry_after = response.headers().get(header::RETRY_AFTER);
            let retry_after = retry_after.and_then(|value| value.to_str().ok());
            let retry_after = retry_after.and_then(|text| text.parse::<u32>().ok());
            return Err(ApiError::RateLimited {
                refusal: refusal::RATE_LIMITED,
                retry_after: retry_after.unwrap_or(1).max(1),
            });
        }
        _ => return Err(SILENT),
    }
    let bytes = read_capped(response, ANSWER_CAP)
        .await
        .map_err(|_| SILENT)?;
    let record: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| SILENT)?;
    let identity_key = record["identity_key"].as_str().ok_or(SILENT)?;
    let home = record["home"].as_str().ok_or(SILENT)?;
    Ok(Some((key(identity_key)?, home.to_owned())))
}

fn key(text: &str) -> ApiResult<[u8; 32]> {
    let key = unb64(text).and_then(|bytes| bytes.try_into().ok());
    key.ok_or(SILENT)
}
