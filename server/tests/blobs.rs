//! Uploads and plain downloads (docs/guidelines/delivery.md D11, D12, D13):
//! a blob of a Padmé length started with its group's token, filled in
//! pieces at the offset the server holds, read whole or by one range, and
//! the refusals of each step.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::body::Body;
use axum::http::request::Builder;
use axum::http::{Method, Request, StatusCode, header};
use support::agent::pair_agent;
use support::client::{TestClient, random_bytes};
use support::group::{TestGroup, welcome};
use support::{TestCell, TestResponse, key_package_ref};

/// A request carrying `token` as its bearer and naming `group`.
fn with_token(method: Method, path: &str, token: &str, group: &str) -> Builder {
    Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header("flare-group", group)
}

/// A cell and a group of one device.
async fn fresh() -> (TestCell, TestGroup) {
    let cell = TestCell::start().await;
    let group = TestGroup::create(&cell, &TestClient::new_account(&cell).await).await;
    (cell, group)
}

async fn start_as(cell: &TestCell, token: &str, group: &str, length: u64) -> TestResponse {
    let request = with_token(Method::POST, "/v1/blobs", token, group)
        .header("upload-length", length.to_string())
        .header("upload-complete", "?0");
    cell.send(request.body(Body::empty()).unwrap()).await
}

/// Starts an upload with the group's token: its upload id and blob id.
async fn start(cell: &TestCell, group: &TestGroup, length: u64) -> (String, String) {
    let started = start_as(cell, &group.bearer(), &group.group_id, length).await;
    assert_eq!(started.status, StatusCode::CREATED);
    let upload = started.json();
    let upload_id = upload["upload_id"].as_str().unwrap().to_owned();
    let location = started.headers[header::LOCATION].to_str().unwrap();
    assert_eq!(location, format!("/v1/uploads/{upload_id}"));
    (upload_id, upload["blob_id"].as_str().unwrap().to_owned())
}

async fn patch(cell: &TestCell, upload_id: &str, at: u64, bytes: &[u8]) -> TestResponse {
    let request = Request::patch(format!("/v1/uploads/{upload_id}"))
        .header("upload-offset", at.to_string())
        .header(header::CONTENT_TYPE, "application/partial-upload");
    cell.send(request.body(Body::from(bytes.to_vec())).unwrap())
        .await
}

/// The status, offset and completion a HEAD of the upload answers.
async fn head(cell: &TestCell, upload_id: &str) -> (StatusCode, Option<u64>, Option<String>) {
    let request = Request::head(format!("/v1/uploads/{upload_id}"));
    let answer = cell.send(request.body(Body::empty()).unwrap()).await;
    let text = |name: &str| {
        answer
            .headers
            .get(name)
            .map(|value| value.to_str().unwrap().to_owned())
    };
    let offset = text("upload-offset").map(|value| value.parse().unwrap());
    (answer.status, offset, text("upload-complete"))
}

async fn get(cell: &TestCell, group: &TestGroup, id: &str, range: Option<&str>) -> TestResponse {
    let path = format!("/v1/blobs/{id}");
    let mut request = with_token(Method::GET, &path, &group.bearer(), &group.group_id);
    if let Some(range) = range {
        request = request.header(header::RANGE, range);
    }
    cell.send(request.body(Body::empty()).unwrap()).await
}

/// A cell, a group of one device, and a whole blob of `length` bytes.
async fn uploaded(length: usize) -> (TestCell, TestGroup, String, Vec<u8>) {
    let (cell, group) = fresh().await;
    let bytes = random_bytes(length);
    let (upload_id, blob_id) = start(&cell, &group, length as u64).await;
    assert_eq!(
        patch(&cell, &upload_id, 0, &bytes).await.status,
        StatusCode::NO_CONTENT
    );
    (cell, group, blob_id, bytes)
}

fn staging(cell: &TestCell, upload_id: &str) -> std::path::PathBuf {
    let local = upload_id.split('@').next().unwrap();
    cell.state.config.upload_dir.join(local)
}

#[tokio::test]
async fn upload_in_three_pieces_with_a_wrong_offset_in_the_middle() {
    let (cell, group) = fresh().await;
    let bytes = random_bytes(1024);
    let (upload_id, blob_id) = start(&cell, &group, 1024).await;
    let first = patch(&cell, &upload_id, 0, &bytes[..300]).await;
    assert_eq!(first.status, StatusCode::NO_CONTENT);
    assert_eq!(first.headers["upload-offset"], "300");
    let wrong = patch(&cell, &upload_id, 200, &bytes[200..600]).await;
    assert_eq!(wrong.status, StatusCode::CONFLICT);
    let (_, offset, _) = head(&cell, &upload_id).await;
    let offset = offset.unwrap() as usize;
    assert_eq!(offset, 300);
    let second = patch(&cell, &upload_id, 300, &bytes[300..600]).await;
    assert_eq!(second.status, StatusCode::NO_CONTENT);
    let last = patch(&cell, &upload_id, 600, &bytes[600..]).await;
    assert_eq!(last.headers["upload-offset"], "1024");
    let read = get(&cell, &group, &blob_id, None).await;
    assert_eq!(read.status, StatusCode::OK);
    assert_eq!(read.body.as_ref(), bytes.as_slice());
}

#[tokio::test]
async fn head_reports_offset_and_completion() {
    let (cell, group) = fresh().await;
    let (upload_id, _) = start(&cell, &group, 104).await;
    let fresh = head(&cell, &upload_id).await;
    assert_eq!(
        fresh,
        (StatusCode::NO_CONTENT, Some(0), Some("?0".to_owned()))
    );
    patch(&cell, &upload_id, 0, &[7; 50]).await;
    assert_eq!(head(&cell, &upload_id).await.1, Some(50));
    patch(&cell, &upload_id, 50, &[7; 54]).await;
    let done = head(&cell, &upload_id).await;
    assert_eq!(
        done,
        (StatusCode::NO_CONTENT, Some(104), Some("?1".to_owned()))
    );
}

#[tokio::test]
async fn ranged_download_answers_206_with_content_range() {
    let (cell, group, blob_id, bytes) = uploaded(1024).await;
    let cases = [
        ("bytes=10-19", 10, 19),
        ("bytes=1000-", 1000, 1023),
        ("bytes=-24", 1000, 1023),
    ];
    for (range, start, end) in cases {
        let read = get(&cell, &group, &blob_id, Some(range)).await;
        assert_eq!(read.status, StatusCode::PARTIAL_CONTENT, "{range}");
        let expected = format!("bytes {start}-{end}/1024");
        assert_eq!(read.headers[header::CONTENT_RANGE], expected.as_str());
        assert_eq!(
            read.headers[header::CONTENT_LENGTH],
            (end - start + 1).to_string().as_str()
        );
        assert_eq!(read.body.as_ref(), &bytes[start..=end]);
    }
    let whole = get(&cell, &group, &blob_id, None).await;
    assert_eq!(whole.headers[header::ACCEPT_RANGES], "bytes");
    assert_eq!(
        whole.headers[header::CONTENT_TYPE],
        "application/octet-stream"
    );
}

#[tokio::test]
async fn unsatisfiable_range_is_416() {
    let (cell, group, blob_id, _) = uploaded(104).await;
    for range in ["bytes=104-", "bytes=500-600", "bytes=-0"] {
        let read = get(&cell, &group, &blob_id, Some(range)).await;
        assert_eq!(read.status, StatusCode::RANGE_NOT_SATISFIABLE, "{range}");
        assert_eq!(read.headers[header::CONTENT_RANGE], "bytes */104");
        assert_eq!(read.json()["status"], 416);
    }
}

#[tokio::test]
async fn multi_range_is_served_whole() {
    let (cell, group, blob_id, bytes) = uploaded(104).await;
    for range in ["bytes=0-1,5-9", "bytes=x-y", "items=0-3"] {
        let read = get(&cell, &group, &blob_id, Some(range)).await;
        assert_eq!(read.status, StatusCode::OK, "{range}");
        assert_eq!(read.body.as_ref(), bytes.as_slice());
    }
}

#[tokio::test]
async fn oversize_start_is_413() {
    let (cell, group) = fresh().await;
    let over = 104_857_600 + 4_194_304;
    let over = start_as(&cell, &group.bearer(), &group.group_id, over).await;
    assert_eq!(over.status, StatusCode::PAYLOAD_TOO_LARGE);
    let limit = start_as(&cell, &group.bearer(), &group.group_id, 104_857_600).await;
    assert_eq!(limit.status, StatusCode::CREATED);
}

#[tokio::test]
async fn a_length_that_is_not_padme_is_422() {
    let (cell, group) = fresh().await;
    for length in [1023, 100_000_001] {
        let refused = start_as(&cell, &group.bearer(), &group.group_id, length).await;
        assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY, "{length}");
    }
}

#[tokio::test]
async fn append_past_the_declared_length_is_413_and_keeps_the_offset() {
    let (cell, group) = fresh().await;
    let (upload_id, _) = start(&cell, &group, 104).await;
    patch(&cell, &upload_id, 0, &[1; 60]).await;
    let past = patch(&cell, &upload_id, 60, &[2; 45]).await;
    assert_eq!(past.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(head(&cell, &upload_id).await.1, Some(60));
    let staged = std::fs::metadata(staging(&cell, &upload_id)).unwrap().len();
    assert_eq!(staged, 60);
    assert_eq!(
        patch(&cell, &upload_id, 60, &[2; 44]).await.status,
        StatusCode::NO_CONTENT
    );
}

#[tokio::test]
async fn missing_or_bad_upload_headers_are_422() {
    let (cell, group) = fresh().await;
    let blobs = || with_token(Method::POST, "/v1/blobs", &group.bearer(), &group.group_id);
    let requests = [
        blobs().header("upload-complete", "?0"),
        blobs()
            .header("upload-length", "many")
            .header("upload-complete", "?0"),
        blobs()
            .header("upload-length", "0")
            .header("upload-complete", "?0"),
        blobs().header("upload-length", "104"),
        blobs()
            .header("upload-length", "104")
            .header("upload-complete", "?1"),
    ];
    for request in requests {
        let refused = cell.send(request.body(Body::empty()).unwrap()).await;
        assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    }
    let (upload_id, _) = start(&cell, &group, 104).await;
    let no_offset = Request::patch(format!("/v1/uploads/{upload_id}"));
    let refused = cell
        .send(no_offset.body(Body::from(vec![1; 4])).unwrap())
        .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(head(&cell, &upload_id).await.1, Some(0));
}

#[tokio::test]
async fn unknown_blob_and_unknown_upload_are_404() {
    let (cell, group, _, _) = uploaded(104).await;
    let unknown = "aaaaaaaaaaaaaaaaaaaaaaaaab@cell.test";
    for id in [
        unknown,
        "not-an-id",
        "aaaaaaaaaaaaaaaaaaaaaaaaab@other.test",
    ] {
        assert_eq!(
            get(&cell, &group, id, None).await.status,
            StatusCode::NOT_FOUND,
            "{id}"
        );
        assert_eq!(head(&cell, id).await.0, StatusCode::NOT_FOUND, "{id}");
        assert_eq!(
            patch(&cell, id, 0, b"x").await.status,
            StatusCode::NOT_FOUND,
            "{id}"
        );
    }
}

#[tokio::test]
async fn cancel_removes_the_staging_file() {
    let (cell, group) = fresh().await;
    let (upload_id, blob_id) = start(&cell, &group, 104).await;
    patch(&cell, &upload_id, 0, &[3; 10]).await;
    assert!(staging(&cell, &upload_id).exists());
    let cancel = Request::delete(format!("/v1/uploads/{upload_id}"));
    let cancelled = cell.send(cancel.body(Body::empty()).unwrap()).await;
    assert_eq!(cancelled.status, StatusCode::NO_CONTENT);
    assert!(!staging(&cell, &upload_id).exists());
    assert_eq!(head(&cell, &upload_id).await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        get(&cell, &group, &blob_id, None).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn cancel_after_completion_keeps_the_blob() {
    let (cell, group) = fresh().await;
    let (upload_id, blob_id) = start(&cell, &group, 104).await;
    patch(&cell, &upload_id, 0, &[3; 104]).await;
    let cancel = Request::delete(format!("/v1/uploads/{upload_id}"));
    let cancelled = cell.send(cancel.body(Body::empty()).unwrap()).await;
    assert_eq!(cancelled.status, StatusCode::NO_CONTENT);
    let read = get(&cell, &group, &blob_id, None).await;
    assert_eq!(read.status, StatusCode::OK);
    assert_eq!(read.body.as_ref(), &[3; 104]);
}

#[tokio::test]
async fn wrong_or_missing_token_is_401() {
    let (cell, group, blob_id, _) = uploaded(104).await;
    let wrong = support::client::b64url(&random_bytes(32));
    assert_eq!(
        start_as(&cell, &wrong, &group.group_id, 104).await.status,
        StatusCode::UNAUTHORIZED
    );
    let path = format!("/v1/blobs/{blob_id}");
    let read = with_token(Method::GET, &path, &wrong, &group.group_id);
    let read = cell.send(read.body(Body::empty()).unwrap()).await;
    assert_eq!(read.status, StatusCode::UNAUTHORIZED);
    let bare = Request::post("/v1/blobs")
        .header("flare-group", &group.group_id)
        .header("upload-length", "104")
        .header("upload-complete", "?0");
    let bare = cell.send(bare.body(Body::empty()).unwrap()).await;
    assert_eq!(bare.status, StatusCode::UNAUTHORIZED);
    let bare = Request::get(&path).header("flare-group", &group.group_id);
    let bare = cell.send(bare.body(Body::empty()).unwrap()).await;
    assert_eq!(bare.status, StatusCode::UNAUTHORIZED);
}

/// A sponsor, its agent, and a group of the sponsor's the agent was
/// welcomed into.
async fn agent_in_a_group(cell: &TestCell) -> (TestClient, support::agent::TestAgent, TestGroup) {
    let sponsor = TestClient::new_account(cell).await;
    let agent = pair_agent(cell, &sponsor, 30).await;
    let mut group = TestGroup::create(cell, &sponsor).await;
    let reference = key_package_ref(&agent.key_packages[0], &cell.host);
    let welcomed = group
        .commit(cell, vec![welcome(&[reference], b"welcome")], &[])
        .await;
    assert_eq!(welcomed.status, StatusCode::OK);
    (sponsor, agent, group)
}

#[tokio::test]
async fn a_token_without_flare_group_is_401() {
    let cell = TestCell::start().await;
    let (_, agent, group) = agent_in_a_group(&cell).await;
    for token in [group.bearer(), agent.token.clone()] {
        let request = Request::post("/v1/blobs")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header("upload-length", "104")
            .header("upload-complete", "?0");
        let refused = cell.send(request.body(Body::empty()).unwrap()).await;
        assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
        let twice = with_token(Method::POST, "/v1/blobs", &token, &group.group_id)
            .header("flare-group", &group.group_id)
            .header("upload-length", "104")
            .header("upload-complete", "?0");
        let refused = cell.send(twice.body(Body::empty()).unwrap()).await;
        assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
    }
}

#[tokio::test]
async fn previous_epochs_token_cannot_start_an_upload() {
    let cell = TestCell::start().await;
    let mut group = TestGroup::create(&cell, &TestClient::new_account(&cell).await).await;
    let old = group.bearer();
    assert_eq!(
        group.commit(&cell, Vec::new(), &[]).await.status,
        StatusCode::OK
    );
    let refused = start_as(&cell, &old, &group.group_id, 104).await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        start_as(&cell, &group.bearer(), &group.group_id, 104)
            .await
            .status,
        StatusCode::CREATED
    );
}

#[tokio::test]
async fn agent_token_starts_an_upload() {
    let cell = TestCell::start().await;
    let (sponsor, agent, group) = agent_in_a_group(&cell).await;
    let started = start_as(&cell, &agent.token, &group.group_id, 104).await;
    assert_eq!(started.status, StatusCode::CREATED);
    let other = TestGroup::create(&cell, &sponsor).await;
    let refused = start_as(&cell, &agent.token, &other.group_id, 104).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    let path = format!("/v1/agents/{}", agent.agent_id);
    let revoked = sponsor.signed(&cell, Method::DELETE, &path, None).await;
    assert_eq!(revoked.status, StatusCode::NO_CONTENT);
    let refused = start_as(&cell, &agent.token, &group.group_id, 104).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
}
