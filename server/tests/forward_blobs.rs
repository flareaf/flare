//! A group's files live on its home (docs/guidelines/delivery.md D12, D13; cells.md C7; decision 34).
//!
//! A group homed on cell 1 with members on cell 1; its token is the
//! test's. Uploads, their pieces and reads sent to cell 2 land on cell 1,
//! and cell 2's `blobs` and `uploads` tables stay empty.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use flare_server::address::UploadId;
use support::client::{TestClient, random_bytes};
use support::group::{TestGroup, claimed_refs, welcome};
use support::server::{TestServer, db};
use support::{TestCell, TestResponse};

const LENGTH: usize = 104;

/// The pair, and a group of two members homed on cell 1.
async fn setup() -> (TestServer, TestGroup) {
    let server = TestServer::start_pair().await;
    let home = &server.cells[0];
    let owner = TestClient::new_account(home).await;
    let member = TestClient::new_account(home).await;
    let mut group = TestGroup::create(home, &owner).await;
    let refs = claimed_refs(home, &member).await;
    let added = group.commit(home, vec![welcome(&refs, b"w")], &[]).await;
    assert_eq!(added.status, StatusCode::OK);
    (server, group)
}

fn start_request(group: &TestGroup, bearer: Option<&str>, named: bool) -> Request<Body> {
    let mut request = Request::post("/v1/blobs")
        .header("upload-length", LENGTH.to_string())
        .header("upload-complete", "?0");
    if let Some(bearer) = bearer {
        request = request.header(header::AUTHORIZATION, format!("Bearer {bearer}"));
    }
    if named {
        request = request.header("flare-group", &group.group_id);
    }
    request.body(Body::empty()).unwrap()
}

/// An upload started through `cell`: its id and its blob's id.
async fn start(cell: &TestCell, group: &TestGroup) -> (String, String) {
    let started = cell
        .send(start_request(group, Some(&group.bearer()), true))
        .await;
    assert_eq!(started.status, StatusCode::CREATED, "{:?}", started.body);
    let upload = started.json();
    let upload_id = upload["upload_id"].as_str().unwrap().to_owned();
    let location = started.headers[header::LOCATION].to_str().unwrap();
    assert_eq!(location, format!("/v1/uploads/{upload_id}"));
    (upload_id, upload["blob_id"].as_str().unwrap().to_owned())
}

async fn patch(cell: &TestCell, upload_id: &str, at: usize, bytes: &[u8]) -> TestResponse {
    let request = Request::patch(format!("/v1/uploads/{upload_id}"))
        .header("upload-offset", at.to_string())
        .header(header::CONTENT_TYPE, "application/partial-upload");
    cell.send(request.body(Body::from(bytes.to_vec())).unwrap())
        .await
}

fn read_request(method: Method, blob_id: &str, group: Option<&TestGroup>) -> Request<Body> {
    let mut request = Request::builder()
        .method(method)
        .uri(format!("/v1/blobs/{blob_id}"));
    if let Some(group) = group {
        request = request
            .header(header::AUTHORIZATION, format!("Bearer {}", group.bearer()))
            .header("flare-group", &group.group_id);
    }
    request.body(Body::empty()).unwrap()
}

/// `SELECT <what> FROM blobs WHERE blob_id = ?` on `cell`.
fn blob_column(cell: &TestCell, what: &str, blob_id: &str) -> i64 {
    let conn = db(cell);
    let sql = format!("SELECT {what} FROM blobs WHERE blob_id = ?1");
    conn.query_row(&sql, [blob_id], |row| row.get(0)).unwrap()
}

/// Cell 2 holds no blob and no upload.
fn nothing_on_cell_2(server: &TestServer) {
    let conn = db(&server.cells[1]);
    for table in ["blobs", "uploads"] {
        let sql = format!("SELECT count(*) FROM {table}");
        let rows: i64 = conn.query_row(&sql, [], |row| row.get(0)).unwrap();
        assert_eq!(rows, 0, "{table}");
    }
}

#[tokio::test]
async fn an_upload_for_a_group_homed_on_the_other_cell_lands_on_its_home() {
    let (server, mut group) = setup().await;
    let via = &server.cells[1];
    let (upload_id, blob_id) = start(via, &group).await;
    assert!(upload_id.ends_with("@c1.test") && blob_id.ends_with("@c1.test"));
    let bytes = random_bytes(LENGTH);
    let first = patch(via, &upload_id, 0, &bytes[..50]).await;
    assert_eq!(first.status, StatusCode::NO_CONTENT, "{:?}", first.body);
    let head = Request::head(format!("/v1/uploads/{upload_id}"));
    let offset = via.send(head.body(Body::empty()).unwrap()).await;
    assert_eq!(offset.status, StatusCode::NO_CONTENT);
    assert_eq!(offset.headers["upload-offset"], "50");
    let last = patch(via, &upload_id, 50, &bytes[50..]).await;
    assert_eq!(last.status, StatusCode::NO_CONTENT);
    assert_eq!(last.headers["upload-offset"], LENGTH.to_string().as_str());
    let home = &server.cells[0];
    assert_eq!(blob_column(home, "size", &blob_id), 104);
    assert_eq!(blob_column(home, "readers", &blob_id), 1);
    let read = home
        .send(read_request(Method::GET, &blob_id, Some(&group)))
        .await;
    assert_eq!(read.body.as_ref(), bytes.as_slice());
    let stale = group.bearer();
    let next = group.commit(home, Vec::new(), &[]).await;
    assert_eq!(next.status, StatusCode::OK);
    let old = via.send(start_request(&group, Some(&stale), true)).await;
    assert_eq!(old.status, StatusCode::UNAUTHORIZED);
    let unnamed = via
        .send(start_request(&group, Some(&group.bearer()), false))
        .await;
    assert_eq!(unnamed.status, StatusCode::UNAUTHORIZED);
    nothing_on_cell_2(&server);
    server.stop().await;
}

#[tokio::test]
async fn a_cancel_through_another_cell_reaches_the_home() {
    let (server, group) = setup().await;
    let (upload_id, _blob_id) = start(&server.cells[1], &group).await;
    let cancel = Request::delete(format!("/v1/uploads/{upload_id}"));
    let cancelled = server.cells[1]
        .send(cancel.body(Body::empty()).unwrap())
        .await;
    assert_eq!(cancelled.status, StatusCode::NO_CONTENT);
    let id: UploadId = upload_id.parse().unwrap();
    let held = server.cells[0].state.store.upload_get(id).await.unwrap();
    assert!(held.is_none());
    nothing_on_cell_2(&server);
    server.stop().await;
}

/// A blob of `LENGTH` random bytes uploaded on cell 1: its id and bytes.
async fn uploaded(server: &TestServer, group: &TestGroup) -> (String, Vec<u8>) {
    let (upload_id, blob_id) = start(&server.cells[0], group).await;
    let bytes = random_bytes(LENGTH);
    let done = patch(&server.cells[0], &upload_id, 0, &bytes).await;
    assert_eq!(done.status, StatusCode::NO_CONTENT);
    (blob_id, bytes)
}

#[tokio::test]
async fn a_blob_on_the_other_cell_is_downloaded_and_resumed() {
    let (server, group) = setup().await;
    let (blob_id, bytes) = uploaded(&server, &group).await;
    let via = &server.cells[1];
    let whole = via
        .send(read_request(Method::GET, &blob_id, Some(&group)))
        .await;
    assert_eq!(whole.status, StatusCode::OK);
    assert_eq!(whole.body.as_ref(), bytes.as_slice());
    let mut ranged = read_request(Method::GET, &blob_id, Some(&group));
    let range = "bytes=40-".parse().unwrap();
    ranged.headers_mut().insert(header::RANGE, range);
    let rest = via.send(ranged).await;
    assert_eq!(rest.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(rest.body.as_ref(), &bytes[40..]);
    assert_eq!(rest.headers[header::CONTENT_RANGE], "bytes 40-103/104");
    let bare = via.send(read_request(Method::GET, &blob_id, None)).await;
    assert_eq!(bare.status, StatusCode::UNAUTHORIZED);
    nothing_on_cell_2(&server);
    server.stop().await;
}

#[tokio::test]
async fn a_head_through_another_cell_gives_the_size() {
    let (server, group) = setup().await;
    let (blob_id, _bytes) = uploaded(&server, &group).await;
    let head = server.cells[1]
        .send(read_request(Method::HEAD, &blob_id, Some(&group)))
        .await;
    assert_eq!(head.status, StatusCode::OK);
    assert_eq!(head.headers[header::CONTENT_LENGTH], "104");
    assert_eq!(head.headers[header::ACCEPT_RANGES], "bytes");
    assert!(head.body.is_empty());
    nothing_on_cell_2(&server);
    server.stop().await;
}

#[tokio::test]
async fn a_device_read_through_another_cell_is_judged_by_the_home() {
    let (server, group) = setup().await;
    let (blob_id, _bytes) = uploaded(&server, &group).await;
    let device = TestClient::new_account(&server.cells[1]).await;
    let path = format!("/v1/blobs/{blob_id}");
    let read = device
        .signed(&server.cells[1], Method::GET, &path, None)
        .await;
    assert_eq!(read.status, StatusCode::NOT_FOUND);
    assert_eq!(blob_column(&server.cells[0], "reads", &blob_id), 0);
    nothing_on_cell_2(&server);
    server.stop().await;
}
