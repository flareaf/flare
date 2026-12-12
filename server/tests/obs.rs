//! Observability through the served router (docs/guidelines/observability.md
//! O1-O5): request ids, the fields a line keeps, the monitor's codes.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::io::Write;
use std::sync::{Arc, Mutex};

use axum::body::{Body, Bytes};
use axum::http::{Method, Request, StatusCode};
use flare_server::obs;
use flare_server::service::mailbox::uninterrupted;
use serde_json::Value;
use support::client::{Signing, TestClient, random_bytes};
use support::group::TestGroup;
use support::{TestCell, TestResponse};
use tracing::Instrument;
use tracing::subscriber::DefaultGuard;

/// What a subscriber wrote, shared with the test.
#[derive(Clone, Default)]
struct Lines(Arc<Mutex<Vec<u8>>>);

impl Write for Lines {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Lines {
    /// Every line so far, as JSON.
    fn read(&self) -> Vec<Value> {
        let text = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
        text.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

/// Lines written on this thread while the guard lives.
fn capture() -> (Lines, DefaultGuard) {
    let lines = Lines::default();
    let writer = lines.clone();
    let guard = tracing::subscriber::set_default(obs::subscriber(move || writer.clone()));
    (lines, guard)
}

fn get(path: &str) -> Request<Body> {
    Request::get(path)
        .header("host", "cell.test")
        .body(Body::empty())
        .unwrap()
}

fn request_id(response: &TestResponse) -> String {
    response.headers[obs::REQUEST_ID]
        .to_str()
        .unwrap()
        .to_owned()
}

/// The `request` lines of `lines`.
fn requests(lines: &[Value]) -> Vec<&Value> {
    lines
        .iter()
        .filter(|line| line["message"] == "request")
        .collect()
}

#[tokio::test]
async fn every_response_has_a_request_id() {
    let cell = TestCell::start().await;
    // Every test here holds a subscriber while it logs: `tracing` decides
    // once per call site, for the whole process, whether anyone listens.
    let (_lines, _guard) = capture();
    let client = TestClient::new_account(&cell).await;
    let ok = client.signed(&cell, Method::GET, "/v1/devices", None).await;
    assert_eq!(ok.status, StatusCode::OK);
    assert!(ok.headers.contains_key("flare-nonce"));
    let unsigned = cell.send(get("/v1/devices")).await;
    assert_eq!(unsigned.status, StatusCode::UNAUTHORIZED);
    let unknown = cell.send(get("/v1/nothing")).await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);
    let wrong = Request::put("/v1/accounts").body(Body::empty()).unwrap();
    let wrong = cell.send(wrong).await;
    assert_eq!(wrong.status, StatusCode::METHOD_NOT_ALLOWED);
    let ids: Vec<String> = [&ok, &unsigned, &unknown, &wrong]
        .iter()
        .map(|response| request_id(response))
        .collect();
    assert!(ids.iter().all(|id| !id.is_empty()));
    assert_ne!(ids[0], ids[1]);
}

#[tokio::test(start_paused = true)]
async fn the_deadline_s_408_has_a_request_id_and_a_line() {
    let cell = TestCell::start().await;
    let (lines, _guard) = capture();
    let never = tokio_stream::pending::<Result<Bytes, std::io::Error>>();
    let request = Request::post("/v1/accounts")
        .header("content-digest", "sha-256=:AAAA:")
        .body(Body::from_stream(never));
    let response = cell.send(request.unwrap()).await;
    assert_eq!(response.status, StatusCode::REQUEST_TIMEOUT);
    let id = request_id(&response);
    let lines = lines.read();
    let line = requests(&lines)[0];
    assert_eq!(line["status"], 408);
    assert_eq!(line["request_id"], id);
}

/// `client` makes an account with `X-Forwarded-For` set, signed as its own
/// registration.
async fn forwarded_account(cell: &TestCell, client: &TestClient) -> TestResponse {
    let (keyid, nonce) = (client.key_id(), client.nonce(cell).await);
    let with = Signing {
        keyid: &keyid,
        nonce: &nonce,
        created: cell.clock.unix(),
    };
    let body = serde_json::to_vec(&client.account_body()).unwrap();
    let mut request = client.request(cell, Method::POST, "/v1/accounts", Some(&body), &with);
    let forwarded = "203.0.113.9".parse().unwrap();
    request.headers_mut().insert("x-forwarded-for", forwarded);
    cell.send(request).await
}

/// Spends the network's ten accounts at once, then is refused one more.
async fn refused_account(cell: &TestCell) -> TestResponse {
    for _ in 0..10 {
        let made = forwarded_account(cell, &TestClient::generate()).await;
        assert_eq!(made.status, StatusCode::CREATED);
    }
    let refused = forwarded_account(cell, &TestClient::generate()).await;
    assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS);
    refused
}

#[tokio::test]
async fn every_line_carries_the_request_id() {
    let cell = TestCell::start_limited().await;
    let (lines, _guard) = capture();
    let refused = refused_account(&cell).await;
    let id = request_id(&refused);
    let lines = lines.read();
    let theirs: Vec<&Value> = lines.iter().filter(|l| l["request_id"] == id).collect();
    // The refusal's line, then the request's.
    assert_eq!(theirs.len(), 2);
    assert_eq!(theirs[0]["code"], "limit_account_create");
    assert!(lines.iter().all(|line| line["request_id"].is_string()));
}

#[tokio::test]
async fn a_line_from_uninterrupted_work_carries_the_request_id() {
    let (lines, _guard) = capture();
    let span = tracing::info_span!("request", request_id = "r1");
    let work = uninterrupted(async {
        tracing::info!(target: OURS, code = "x", "work");
        Ok(())
    });
    work.instrument(span).await.unwrap();
    let lines = lines.read();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["request_id"], "r1");
    assert_eq!(lines[0]["code"], "x");
}

#[tokio::test]
async fn route_is_the_template_not_the_uri() {
    let cell = TestCell::start().await;
    let (lines, _guard) = capture();
    let found = cell.send(get("/v1/handles/sam_secret")).await;
    assert_eq!(found.status, StatusCode::NOT_FOUND);
    let purge = Request::builder()
        .method(Method::from_bytes(b"PURGE").unwrap())
        .uri("/v1/accounts")
        .body(Body::empty())
        .unwrap();
    cell.send(purge).await;
    cell.send(get("/v1/nothing/sam_secret")).await;
    let text = lines.text();
    assert!(!text.contains("sam_secret"));
    let lines = lines.read();
    let requests = requests(&lines);
    assert_eq!(requests[0]["route"], "/v1/handles/{handle}");
    assert_eq!(requests[0]["method"], "GET");
    assert_eq!(requests[1]["method"], "other");
    assert_eq!(requests[2]["route"], "unmatched");
    assert_eq!(requests[2]["status"], 404);
}

/// The target of an event this crate logs: the test's own are another
/// crate's.
const OURS: &str = "flare_server::obs_test";

#[tokio::test]
async fn fields_off_the_list_are_dropped() {
    let (lines, _guard) = capture();
    tracing::warn!(
        target: OURS,
        token = "x",
        nonce = "y",
        ciphertext = "z",
        device = "d",
        peer_net = "n",
        code = "kept",
        "refused"
    );
    tracing::debug!(target: OURS, code = "quiet", "not written");
    let small: i32 = -3;
    let large: usize = 7;
    tracing::info!(target: OURS, count = small, "signed");
    tracing::info!(target: OURS, count = large, "unsigned");
    let lines = lines.read();
    assert_eq!(lines.len(), 3);
    let first = lines[0].as_object().unwrap();
    let mut keys: Vec<&str> = first.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["code", "level", "message", "ts"]);
    assert_eq!(lines[1]["count"], -3);
    assert_eq!(lines[2]["count"], 7);
}

#[tokio::test]
async fn another_crates_line_keeps_only_its_target() {
    let (lines, _guard) = capture();
    tracing::warn!(
        target: "h2::proto::ping_pong",
        code = "x",
        "recv PING ack that we never sent: {:?}",
        [203, 0, 113, 9]
    );
    let mut line = lines.read().remove(0);
    let mut keys: Vec<&str> = line
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, ["level", "target", "ts"]);
    assert_eq!(line["target"], "h2::proto::ping_pong");
    // The time's digits may hold "203" by chance; nothing else may.
    line.as_object_mut().unwrap().remove("ts");
    assert!(!line.to_string().contains("203"), "{line}");
}

#[tokio::test]
async fn a_span_field_recorded_again_takes_the_new_value() {
    let (lines, _guard) = capture();
    let span = tracing::info_span!(target: OURS, "request", count = 1);
    span.record("count", 2);
    span.in_scope(|| tracing::info!(target: OURS, "inside"));
    assert_eq!(lines.read()[0]["count"], 2);
}

#[tokio::test]
async fn no_line_holds_a_peer_address() {
    let cell = TestCell::start_limited().await;
    let (lines, _guard) = capture();
    let creator = TestClient::new_account(&cell).await;
    let group = TestGroup::create(&cell, &creator).await;
    let path = format!("/v1/groups/{}/messages", group.group_id);
    let send = Request::post(path)
        .header("authorization", format!("Bearer {}", group.bearer()))
        .header("content-type", "message/mls")
        .header("idempotency-key", "one")
        .header("x-forwarded-for", "203.0.113.9")
        .body(Body::from(random_bytes(64)))
        .unwrap();
    assert_eq!(cell.send(send).await.status, StatusCode::ACCEPTED);
    refused_account(&cell).await;
    assert!(!lines.text().contains("203.0.113"));
    let lines = lines.read();
    let refusal = lines.iter().find(|l| l["code"].is_string()).unwrap();
    let mut keys: Vec<&str> = refusal
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    let expected = ["code", "level", "method", "request_id", "route", "ts"];
    assert_eq!(keys, expected);
    for line in &lines {
        for key in line.as_object().unwrap().keys() {
            let key = key.as_str();
            assert!(
                key == "ts" || key == "level" || obs::ALLOWED.contains(&key),
                "{key}"
            );
        }
    }
}

#[tokio::test]
async fn no_line_holds_ciphertext_or_a_token() {
    let cell = TestCell::start().await;
    let (lines, _guard) = capture();
    let creator = TestClient::new_account(&cell).await;
    let group = TestGroup::create(&cell, &creator).await;
    let body = random_bytes(64);
    let path = format!("/v1/groups/{}/messages", group.group_id);
    let send = Request::post(path)
        .header("authorization", format!("Bearer {}", group.bearer()))
        .header("content-type", "message/mls")
        .header("idempotency-key", "one")
        .body(Body::from(body.clone()))
        .unwrap();
    assert_eq!(cell.send(send).await.status, StatusCode::ACCEPTED);
    let text = lines.text();
    assert!(!text.contains(&group.bearer()));
    assert!(!text.contains(&support::client::b64url(&body)));
    assert!(!requests(&lines.read()).is_empty());
}

#[tokio::test]
async fn monitor_ok() {
    let cell = TestCell::start().await;
    let (lines, _guard) = capture();
    let answered = cell.send(get("/v1/monitor")).await;
    assert_eq!(answered.status, StatusCode::OK);
    assert_eq!(answered.json(), serde_json::json!({"status": "ok"}));
    let lines = lines.read();
    let line = requests(&lines)[0];
    assert_eq!(line["route"], "/v1/monitor");
    assert_eq!(line["status"], 200);
}

#[tokio::test]
async fn monitor_storage_code() {
    let cell = TestCell::start().await;
    let (lines, _guard) = capture();
    std::fs::remove_file(&cell.state.config.db).unwrap();
    let answered = cell.send(get("/v1/monitor")).await;
    assert_eq!(answered.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(answered.json()["detail"], "storage");
    // Why is in the log, beside the request's id.
    let lines = lines.read();
    let why = lines
        .iter()
        .find(|l| l["message"] == "storage check")
        .unwrap();
    assert_eq!(why["error"], "storage: database file is gone");
    assert_eq!(why["request_id"], request_id(&answered));
}

#[tokio::test]
async fn monitor_storage_code_when_the_file_is_emptied() {
    let cell = TestCell::start().await;
    let (_lines, _guard) = capture();
    // The readers' own memory still answers a read: the file is looked at.
    std::fs::File::create(&cell.state.config.db).unwrap();
    let answered = cell.send(get("/v1/monitor")).await;
    assert_eq!(answered.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(answered.json()["detail"], "storage");
}
