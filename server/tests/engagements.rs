//! Engagement invites at the cell (docs/guidelines/keys.md K3, K4, K13;
//! docs/guidelines/envelopes.md E7, E9; docs/guidelines/agents.md A7): a
//! member opens a seat and stores its bundle, the link's holder fetches or
//! declines it, and a decline or an end puts one `seat` item in every
//! mailbox of the room.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use flare_server::sweeper::{self, JOBS};
use serde_json::{Value, json};
use support::agent::rfc3339;
use support::client::{TestClient, b64url, random_bytes};
use support::engagement::{Seat, by_bearer, decline, fetch, new_engagement, open_seat, put_bundle};
use support::group::{TestGroup, kinds, mailbox};
use support::{START, TestCell, TestResponse, refused};

async fn sweep(cell: &TestCell) {
    let jobs: Vec<_> = JOBS
        .iter()
        .copied()
        .filter(|(name, _)| *name == "engagements")
        .collect();
    let results = sweeper::run_jobs(&cell.state, &jobs).await;
    assert!(results.iter().all(|(_, result)| result.is_ok()));
}

/// The seat items in `lines`, as their bodies.
fn seats(lines: &[Value]) -> Vec<Value> {
    let seats = lines.iter().filter(|line| line["kind"] == "seat");
    seats
        .map(|line| {
            let text = line["ciphertext"].as_str().unwrap();
            let bytes = base64_decode(text);
            serde_json::from_slice(&bytes).unwrap()
        })
        .collect()
}

fn base64_decode(text: &str) -> Vec<u8> {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(text)
        .unwrap()
}

/// A room of `sponsor` and `client`, with an open seat and its bundle.
async fn room_with_seat(cell: &TestCell) -> (TestClient, TestClient, TestGroup, Seat, Vec<u8>) {
    let sponsor = TestClient::new_account(cell).await;
    let other = TestClient::new_account(cell).await;
    let mut group = TestGroup::create(cell, &sponsor).await;
    assert_eq!(group.add(cell, &[&other]).await.status, StatusCode::OK);
    let seat = open_seat(cell, &sponsor, &group, START + 86_400).await;
    let bundle = random_bytes(300);
    let stored = put_bundle(cell, &sponsor, &seat, group.epoch, &bundle).await;
    assert_eq!(stored.status, StatusCode::NO_CONTENT, "{:?}", stored.body);
    (sponsor, other, group, seat, bundle)
}

#[tokio::test]
async fn a_declined_seat_tells_the_room_once_and_is_gone() {
    let cell = TestCell::start().await;
    let (sponsor, other, group, seat, bundle) = room_with_seat(&cell).await;
    assert!(seat.selector.starts_with('0'), "{}", seat.selector);
    assert_eq!(seat.selector.len(), 16);

    let fetched = fetch(&cell, &seat).await;
    assert_eq!(fetched.status, StatusCode::OK);
    let fetched = fetched.json();
    assert_eq!(fetched["bundle"], b64url(&bundle));
    assert_eq!(fetched["epoch"], group.epoch);
    assert_eq!(fetched["expires_at"], rfc3339(START + 86_400));

    assert_eq!(decline(&cell, &seat).await.status, StatusCode::NO_CONTENT);
    let expected = json!({"selector": seat.selector, "state": "declined"});
    for member in [&sponsor, &other] {
        let lines = mailbox(&cell, member).await;
        assert_eq!(seats(&lines), std::slice::from_ref(&expected));
        let line = lines.iter().find(|line| line["kind"] == "seat").unwrap();
        assert_eq!(line["group_id"], group.group_id.as_str());
    }
    refused(
        &fetch(&cell, &seat).await,
        StatusCode::GONE,
        "engagement_gone",
    );
    refused(
        &decline(&cell, &seat).await,
        StatusCode::GONE,
        "engagement_gone",
    );
    let stored = put_bundle(&cell, &sponsor, &seat, group.epoch, &bundle).await;
    refused(&stored, StatusCode::GONE, "engagement_gone");
}

#[tokio::test]
async fn a_seat_past_its_end_expires_with_a_notice() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let group = TestGroup::create(&cell, &sponsor).await;
    let seat = open_seat(&cell, &sponsor, &group, START + 3600).await;
    put_bundle(&cell, &sponsor, &seat, 0, b"sealed").await;
    cell.advance(3600);
    // Past its end and before the sweep: already gone to its holder.
    refused(
        &fetch(&cell, &seat).await,
        StatusCode::GONE,
        "engagement_gone",
    );
    sweep(&cell).await;
    let lines = mailbox(&cell, &sponsor).await;
    let expected = json!({"selector": seat.selector, "state": "expired"});
    assert_eq!(seats(&lines), [expected]);
    // A second sweep tells nobody again.
    sweep(&cell).await;
    assert_eq!(kinds(&mailbox(&cell, &sponsor).await), ["seat"]);
    refused(
        &fetch(&cell, &seat).await,
        StatusCode::GONE,
        "engagement_gone",
    );
    // Thirty days after its end the row goes, and the token proves nothing.
    cell.advance(30 * 86_400);
    sweep(&cell).await;
    let unknown = fetch(&cell, &seat).await;
    refused(&unknown, StatusCode::UNAUTHORIZED, "engagement_token");
}

#[tokio::test]
async fn only_a_member_opens_or_feeds_a_seat() {
    let cell = TestCell::start().await;
    let (_, _, group, seat, _) = room_with_seat(&cell).await;
    let stranger = TestClient::new_account(&cell).await;
    let secret = b64url(&random_bytes(32));
    let body = new_engagement(&group, &secret, START + 3600);
    let opened = stranger.signed(&cell, Method::POST, "/v1/engagements", Some(body));
    refused(&opened.await, StatusCode::FORBIDDEN, "not_a_member");
    let stored = put_bundle(&cell, &stranger, &seat, 9, b"x").await;
    refused(&stored, StatusCode::FORBIDDEN, "not_a_member");
    let path = format!("/v1/engagements/{}", seat.selector);
    let withdrawn = stranger.signed(&cell, Method::DELETE, &path, None).await;
    refused(&withdrawn, StatusCode::FORBIDDEN, "not_a_member");
    assert_eq!(fetch(&cell, &seat).await.status, StatusCode::OK);
}

#[tokio::test]
async fn an_invite_ends_within_30_days() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let group = TestGroup::create(&cell, &sponsor).await;
    for ends in [START, START + 30 * 86_400 + 1] {
        let body = new_engagement(&group, "secret", ends);
        let opened = sponsor.signed(&cell, Method::POST, "/v1/engagements", Some(body));
        refused(
            &opened.await,
            StatusCode::UNPROCESSABLE_ENTITY,
            "expires_at",
        );
    }
    open_seat(&cell, &sponsor, &group, START + 30 * 86_400).await;
}

#[tokio::test]
async fn the_bundle_keeps_the_highest_epoch_and_its_bound() {
    let cell = TestCell::start().await;
    let (sponsor, _, _, seat, _) = room_with_seat(&cell).await;
    let large = put_bundle(&cell, &sponsor, &seat, 5, &vec![1; 262_145]).await;
    refused(&large, StatusCode::PAYLOAD_TOO_LARGE, "bundle_too_large");
    let at_bound = put_bundle(&cell, &sponsor, &seat, 5, &vec![2; 262_144]).await;
    assert_eq!(at_bound.status, StatusCode::NO_CONTENT);
    let older = put_bundle(&cell, &sponsor, &seat, 4, b"older").await;
    refused(&older, StatusCode::CONFLICT, "stale_epoch");
    let again = put_bundle(&cell, &sponsor, &seat, 5, b"again").await;
    assert_eq!(again.status, StatusCode::NO_CONTENT);
    let fetched = fetch(&cell, &seat).await.json();
    assert_eq!(fetched["epoch"], 5);
    assert_eq!(fetched["bundle"], b64url(b"again"));
}

#[tokio::test]
async fn a_withdrawn_seat_is_gone_without_a_notice() {
    let cell = TestCell::start().await;
    let (sponsor, other, _, seat, _) = room_with_seat(&cell).await;
    let path = format!("/v1/engagements/{}", seat.selector);
    let withdrawn = sponsor.signed(&cell, Method::DELETE, &path, None).await;
    assert_eq!(withdrawn.status, StatusCode::NO_CONTENT);
    refused(
        &fetch(&cell, &seat).await,
        StatusCode::GONE,
        "engagement_gone",
    );
    assert!(seats(&mailbox(&cell, &other).await).is_empty());
    let again = sponsor.signed(&cell, Method::DELETE, &path, None).await;
    assert_eq!(again.status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn a_wrong_secret_is_answered_as_an_unknown_selector() {
    let cell = TestCell::start().await;
    let (_, _, _, seat, _) = room_with_seat(&cell).await;
    let wrong = Seat {
        selector: seat.selector.clone(),
        host: cell.host.clone(),
        secret: b64url(&random_bytes(32)),
    };
    let unknown = Seat {
        selector: "0aaaaaaaaaaaaaaa".to_owned(),
        host: cell.host.clone(),
        secret: seat.secret.clone(),
    };
    let wrong = fetch(&cell, &wrong).await;
    let unknown = fetch(&cell, &unknown).await;
    refused(&wrong, StatusCode::UNAUTHORIZED, "engagement_token");
    assert_eq!(wrong.json(), unknown.json());
    // The token names one invite and the path another.
    let path = "/v1/engagements/0aaaaaaaaaaaaaaa";
    let other = by_bearer(&cell, Method::GET, path, &seat.bearer());
    refused(
        &cell.send(other).await,
        StatusCode::UNAUTHORIZED,
        "engagement_token",
    );
    // A token for another cell proves nothing here.
    let elsewhere = format!("Bearer {}@other.test/{}", seat.selector, seat.secret);
    let path = format!("/v1/engagements/{}", seat.selector);
    let sent = cell
        .send(by_bearer(&cell, Method::GET, &path, &elsewhere))
        .await;
    assert_eq!(sent.status, StatusCode::UNAUTHORIZED);
    assert_eq!(fetch(&cell, &seat).await.status, StatusCode::OK);
}

#[tokio::test]
async fn a_cell_without_agents_offers_no_engagements() {
    let off = [("FLARE_AGENTS", "off".to_owned())];
    let cell = TestCell::start_with_settings("cell.test", &off).await;
    let sponsor = TestClient::new_account(&cell).await;
    let group = TestGroup::create(&cell, &sponsor).await;
    let body = new_engagement(&group, "secret", START + 3600);
    let opened = sponsor.signed(&cell, Method::POST, "/v1/engagements", Some(body));
    refused(
        &opened.await,
        StatusCode::SERVICE_UNAVAILABLE,
        "agents_not_offered",
    );
    let seat = Seat {
        selector: "0aaaaaaaaaaaaaaa".to_owned(),
        host: cell.host.clone(),
        secret: "secret".to_owned(),
    };
    let fetched = fetch(&cell, &seat).await;
    refused(
        &fetched,
        StatusCode::SERVICE_UNAVAILABLE,
        "agents_not_offered",
    );
    let declined = decline(&cell, &seat).await;
    refused(
        &declined,
        StatusCode::SERVICE_UNAVAILABLE,
        "agents_not_offered",
    );
}

fn preflight(cell: &TestCell, path: &str, origin: &str, method: &str) -> Request<Body> {
    Request::builder()
        .method(Method::OPTIONS)
        .uri(path)
        .header(header::HOST, &cell.host)
        .header(header::ORIGIN, origin)
        .header(header::ACCESS_CONTROL_REQUEST_METHOD, method)
        .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "authorization")
        .body(Body::empty())
        .unwrap()
}

fn allowed_origin(answer: &TestResponse) -> Option<&str> {
    let value = answer.headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN);
    value.map(|value| value.to_str().unwrap())
}

#[tokio::test]
async fn the_site_may_fetch_and_decline_and_no_other_origin() {
    let cell = TestCell::start().await;
    let (_, _, _, seat, _) = room_with_seat(&cell).await;
    let path = format!("/v1/engagements/{}", seat.selector);
    let decline_path = format!("{path}/decline");
    for origin in [
        "https://flareaf.com",
        "http://localhost:4180",
        "http://127.0.0.1:4180",
    ] {
        for (path, method) in [(&path, "GET"), (&decline_path, "POST")] {
            let answer = cell.send(preflight(&cell, path, origin, method)).await;
            assert_eq!(answer.status, StatusCode::NO_CONTENT, "{origin} {method}");
            assert_eq!(allowed_origin(&answer), Some(origin));
            let headers = &answer.headers;
            let allowed = headers.get(header::ACCESS_CONTROL_ALLOW_HEADERS).unwrap();
            assert_eq!(allowed, "authorization");
            assert!(!headers.contains_key(header::ACCESS_CONTROL_ALLOW_CREDENTIALS));
        }
    }
    for origin in [
        "https://evil.example",
        "https://flareaf.com.evil.example",
        "null",
    ] {
        let answer = cell.send(preflight(&cell, &path, origin, "GET")).await;
        assert_eq!(allowed_origin(&answer), None, "{origin}");
    }
    // Neither another method on the path nor a signed operation.
    let delete = cell
        .send(preflight(&cell, &path, "https://flareaf.com", "DELETE"))
        .await;
    assert_eq!(allowed_origin(&delete), None);
    let create = preflight(&cell, "/v1/engagements", "https://flareaf.com", "POST");
    assert_eq!(allowed_origin(&cell.send(create).await), None);
    // The call itself, and its refusals, are readable by the site.
    let mut call = by_bearer(&cell, Method::GET, &path, &seat.bearer());
    let origin = "https://flareaf.com".parse().unwrap();
    call.headers_mut().insert(header::ORIGIN, origin);
    let answer = cell.send(call).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(allowed_origin(&answer), Some("https://flareaf.com"));
    let mut wrong = by_bearer(&cell, Method::GET, &path, "Bearer nothing");
    let origin = "https://flareaf.com".parse().unwrap();
    wrong.headers_mut().insert(header::ORIGIN, origin);
    let answer = cell.send(wrong).await;
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
    assert_eq!(allowed_origin(&answer), Some("https://flareaf.com"));
}
