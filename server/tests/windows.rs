//! Link windows (docs/guidelines/keys.md K8): opened unsigned and limited by
//! network, held open on a long-poll until the one sealed offer, the
//! window's end or the server's stop, and swept an hour after they end.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use flare_server::sweeper;
use serde_json::{Value, json};
use support::client::{TestClient, b64url, random_bytes};
use support::{TestCell, TestResponse};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

const WINDOWS: &str = "/v1/link-windows";

/// Opens a window from the network `forwarded` names, if any.
async fn open_from(cell: &TestCell, forwarded: Option<&str>) -> TestResponse {
    let mut request = Request::post(WINDOWS).header("host", &cell.host);
    if let Some(address) = forwarded {
        request = request.header("x-forwarded-for", address);
    }
    cell.send(request.body(Body::empty()).unwrap()).await
}

/// A new window's id.
async fn open(cell: &TestCell) -> String {
    let opened = open_from(cell, None).await;
    assert_eq!(opened.status, StatusCode::CREATED);
    opened.json()["window_id"].as_str().unwrap().to_owned()
}

/// The window, held for up to `wait` seconds when given.
async fn wait(cell: &TestCell, id: &str, wait: Option<u64>) -> TestResponse {
    let mut request = Request::get(format!("{WINDOWS}/{id}")).header("host", &cell.host);
    if let Some(seconds) = wait {
        request = request.header("prefer", format!("wait={seconds}"));
    }
    cell.send(request.body(Body::empty()).unwrap()).await
}

/// `by` leaves `sealed` in the window.
async fn offer_bytes(cell: &TestCell, by: &TestClient, id: &str, sealed: &str) -> StatusCode {
    let path = format!("{WINDOWS}/{id}/offer");
    let body = json!({"sealed": sealed});
    by.signed(cell, Method::PUT, &path, Some(body)).await.status
}

/// `by` leaves 64 random bytes in the window and returns them as text.
async fn offer(cell: &TestCell, by: &TestClient, id: &str) -> String {
    let sealed = b64url(&random_bytes(64));
    assert_eq!(
        offer_bytes(cell, by, id, &sealed).await,
        StatusCode::NO_CONTENT
    );
    sealed
}

fn state(response: &TestResponse) -> Value {
    assert_eq!(response.status, StatusCode::OK);
    response.json()["state"].clone()
}

#[tokio::test]
async fn open_returns_a_waiting_window_for_ten_minutes() {
    let cell = TestCell::start().await;
    let opened = open_from(&cell, None).await;
    assert_eq!(opened.status, StatusCode::CREATED);
    let window = opened.json();
    assert_eq!(window["state"], "waiting");
    assert_eq!(window["sealed"], Value::Null);
    let ends = OffsetDateTime::parse(window["expires_at"].as_str().unwrap(), &Rfc3339).unwrap();
    assert_eq!(ends.unix_timestamp(), cell.clock.unix() + 600);
    let id = window["window_id"].as_str().unwrap();
    assert!(id.ends_with(&format!("@{}", cell.host)), "{id}");
}

#[tokio::test]
async fn wait_returns_at_once_when_already_offered() {
    let cell = TestCell::start().await;
    let (id, device) = (open(&cell).await, TestClient::new_account(&cell).await);
    let sealed = offer(&cell, &device, &id).await;
    let answered = wait(&cell, &id, Some(25)).await;
    assert_eq!(state(&answered), "offered");
    assert_eq!(answered.json()["sealed"], sealed);
}

#[tokio::test(start_paused = true)]
async fn wait_is_woken_by_an_offer() {
    let cell = TestCell::start().await;
    let (id, device) = (open(&cell).await, TestClient::new_account(&cell).await);
    let started = tokio::time::Instant::now();
    let offered = async {
        while !cell.state.windows.is_open(&id) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        offer(&cell, &device, &id).await
    };
    let (answered, sealed) = tokio::join!(wait(&cell, &id, Some(25)), offered);
    assert_eq!(state(&answered), "offered");
    assert_eq!(answered.json()["sealed"], sealed);
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[tokio::test(start_paused = true)]
async fn wait_times_out_as_waiting() {
    let cell = TestCell::start().await;
    let id = open(&cell).await;
    let started = tokio::time::Instant::now();
    assert_eq!(state(&wait(&cell, &id, Some(25)).await), "waiting");
    let took = started.elapsed();
    assert!(took >= Duration::from_secs(25) && took < Duration::from_secs(26));
    assert!(!cell.state.windows.is_open(&id));
}

#[tokio::test(start_paused = true)]
async fn wait_is_cut_to_the_time_the_window_has_left() {
    let cell = TestCell::start().await;
    let id = open(&cell).await;
    cell.advance(595);
    let started = tokio::time::Instant::now();
    assert_eq!(state(&wait(&cell, &id, Some(25)).await), "waiting");
    let took = started.elapsed();
    assert!(took >= Duration::from_secs(5) && took < Duration::from_secs(6));
}

#[tokio::test(start_paused = true)]
async fn wait_ends_when_the_server_stops() {
    let cell = TestCell::start().await;
    let id = open(&cell).await;
    let started = tokio::time::Instant::now();
    let stop = async {
        while !cell.state.windows.is_open(&id) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        cell.state.closing.begin();
    };
    let (answered, ()) = tokio::join!(wait(&cell, &id, Some(25)), stop);
    assert_eq!(state(&answered), "waiting");
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[tokio::test]
async fn wait_without_prefer_returns_at_once() {
    let cell = TestCell::start().await;
    let id = open(&cell).await;
    assert_eq!(state(&wait(&cell, &id, None).await), "waiting");
    assert!(!cell.state.windows.is_open(&id));
}

#[tokio::test]
async fn expired_window_answers_expired_and_hides_the_offer() {
    let cell = TestCell::start().await;
    let (id, device) = (open(&cell).await, TestClient::new_account(&cell).await);
    offer(&cell, &device, &id).await;
    cell.advance(601);
    let answered = wait(&cell, &id, Some(25)).await;
    assert_eq!(state(&answered), "expired");
    assert_eq!(answered.json()["sealed"], Value::Null);
}

#[tokio::test]
async fn second_offer_is_409() {
    let cell = TestCell::start().await;
    let (id, device) = (open(&cell).await, TestClient::new_account(&cell).await);
    offer(&cell, &device, &id).await;
    let again = offer_bytes(&cell, &device, &id, &b64url(&random_bytes(8))).await;
    assert_eq!(again, StatusCode::CONFLICT);
}

#[tokio::test]
async fn offer_to_an_expired_window_is_410() {
    let cell = TestCell::start().await;
    let (id, device) = (open(&cell).await, TestClient::new_account(&cell).await);
    cell.advance(600);
    let late = offer_bytes(&cell, &device, &id, &b64url(&random_bytes(8))).await;
    assert_eq!(late, StatusCode::GONE);
}

#[tokio::test]
async fn offer_to_unknown_window_is_404() {
    let cell = TestCell::start().await;
    let device = TestClient::new_account(&cell).await;
    let sealed = b64url(&random_bytes(8));
    let unknown = format!("aaaaaaaaaaaaaaaaaaaaaaaaaa@{}", cell.host);
    for id in [
        unknown.as_str(),
        "not-a-window",
        "aaaaaaaaaaaaaaaaaaaaaaaaaa@elsewhere.test",
    ] {
        assert_eq!(
            offer_bytes(&cell, &device, id, &sealed).await,
            StatusCode::NOT_FOUND,
            "{id}"
        );
    }
}

#[tokio::test]
async fn unknown_or_malformed_window_is_404_on_wait() {
    let cell = TestCell::start().await;
    let unknown = format!("aaaaaaaaaaaaaaaaaaaaaaaaaa@{}", cell.host);
    for id in [
        unknown.as_str(),
        "not-a-window",
        "aaaaaaaaaaaaaaaaaaaaaaaaaa@elsewhere.test",
    ] {
        let answered = wait(&cell, id, None).await;
        assert_eq!(answered.status, StatusCode::NOT_FOUND, "{id}");
        assert_eq!(answered.json()["detail"], "no such window");
    }
}

#[tokio::test]
async fn unsigned_offer_is_401_and_an_agents_is_403() {
    let cell = TestCell::start().await;
    let id = open(&cell).await;
    let path = format!("{WINDOWS}/{id}/offer");
    let body = serde_json::to_vec(&json!({"sealed": b64url(&random_bytes(8))})).unwrap();
    let unsigned = Request::put(&path)
        .header("host", &cell.host)
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    assert_eq!(cell.send(unsigned).await.status, StatusCode::UNAUTHORIZED);
    let sponsor = TestClient::new_account(&cell).await;
    let agent = sponsor.store_agent(&cell, None).await;
    let refused = offer_bytes(&cell, &agent, &id, &b64url(&random_bytes(8))).await;
    assert_eq!(refused, StatusCode::FORBIDDEN);
    assert_eq!(state(&wait(&cell, &id, None).await), "waiting");
}

#[tokio::test]
async fn oversized_or_malformed_sealed_is_422() {
    let cell = TestCell::start().await;
    let (id, device) = (open(&cell).await, TestClient::new_account(&cell).await);
    for sealed in [
        b64url(&random_bytes(4097)),
        String::new(),
        "not base64url!".to_owned(),
    ] {
        let answered = offer_bytes(&cell, &device, &id, &sealed).await;
        assert_eq!(answered, StatusCode::UNPROCESSABLE_ENTITY);
    }
    // The most it takes is 4096 bytes.
    let largest = b64url(&random_bytes(4096));
    assert_eq!(
        offer_bytes(&cell, &device, &id, &largest).await,
        StatusCode::NO_CONTENT
    );
}

#[tokio::test]
async fn sweeper_removes_windows_that_ended_over_an_hour_ago() {
    let cell = TestCell::start().await;
    let old = open(&cell).await;
    cell.advance(3600);
    let recent = open(&cell).await;
    // The old one ended 4201 seconds ago, the recent one 601.
    cell.advance(601 + 600);
    let results = sweeper::run_once(&cell.state).await;
    let (_, swept) = results
        .iter()
        .find(|(job, _)| *job == "link_windows")
        .unwrap();
    assert_eq!(*swept.as_ref().unwrap(), 1);
    assert_eq!(wait(&cell, &old, None).await.status, StatusCode::NOT_FOUND);
    assert_eq!(state(&wait(&cell, &recent, None).await), "expired");
}

#[tokio::test]
async fn opening_windows_is_limited_per_network() {
    let cell = TestCell::start_limited().await;
    for _ in 0..20 {
        let opened = open_from(&cell, Some("203.0.113.9")).await;
        assert_eq!(opened.status, StatusCode::CREATED);
    }
    let refused = open_from(&cell, Some("203.0.113.10")).await;
    assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(refused.json()["status"], 429);
    let elsewhere = open_from(&cell, Some("198.51.100.7")).await;
    assert_eq!(elsewhere.status, StatusCode::CREATED);
}
