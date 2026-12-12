//! Refusals a client can tell apart (ARCHITECTURE.md §5; decisions 40 and 41
//! of the backend roadmap): every problem body carries a code from the one
//! list the `Problem` schema enumerates, two meanings under one status are
//! two codes, and every 429 says in `Retry-After` when to send again,
//! through any cell.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use flare_server::api::docs;
use flare_server::refusal;
use flare_server::service::stream::{MAX_BODIES, PING_EVERY, open_with};
use serde_json::Value;
use support::agent::{TestAgent, pair_agent};
use support::client::{Signing, TestClient, b64url, post_json, random_bytes};
use support::group::{TestGroup, welcome};
use support::server::TestServer;
use support::stream::{device_with, open, reader};
use support::{TestCell, TestResponse, key_package_ref};

/// The status, code and detail of a problem.
fn refused(response: &TestResponse) -> (u16, String, Option<String>) {
    assert_eq!(
        response.headers[header::CONTENT_TYPE],
        "application/problem+json"
    );
    let body = response.json();
    let code = body["code"].as_str().unwrap().to_owned();
    let detail = body["detail"].as_str().map(str::to_owned);
    (response.status.as_u16(), code, detail)
}

fn retry_after(response: &TestResponse) -> &str {
    response.headers[header::RETRY_AFTER].to_str().unwrap()
}

/// A sponsor, its agent, and a group the agent was welcomed into.
async fn agent_in_a_group(cell: &TestCell) -> (TestClient, TestAgent, TestGroup) {
    let sponsor = TestClient::new_account(cell).await;
    let agent = pair_agent(cell, &sponsor, 30).await;
    let mut group = TestGroup::create(cell, &sponsor).await;
    let reference = key_package_ref(&agent.key_packages[0], &cell.host);
    let welcomes = vec![welcome(std::slice::from_ref(&reference), b"welcome")];
    assert_eq!(
        group.commit(cell, welcomes, &[]).await.status,
        StatusCode::OK
    );
    (sponsor, agent, group)
}

/// A request to `group`'s `what` with `bearer` under a fresh key.
fn with_token(group: &TestGroup, what: &str, bearer: &str, body: Body) -> Request<Body> {
    let path = format!("/v1/groups/{}/{what}", group.group_id);
    let key = b64url(&random_bytes(16));
    Request::post(path)
        .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
        .header("idempotency-key", key)
        .body(body)
        .unwrap()
}

/// A commit of `group` sent with `bearer`, whatever its current token is.
fn stale_commit(group: &TestGroup, bearer: &str) -> Request<Body> {
    let (body, _) = group.commit_body(Vec::new(), &[]);
    let mut request = post_json(&format!("/v1/groups/{}/commits", group.group_id), &body);
    let headers = request.headers_mut();
    headers.insert(
        header::AUTHORIZATION,
        format!("Bearer {bearer}").parse().unwrap(),
    );
    let key = b64url(&random_bytes(16));
    headers.insert("idempotency-key", key.parse().unwrap());
    request
}

#[test]
fn every_code_is_in_the_problem_schema() {
    let dir = tempfile::tempdir().unwrap();
    docs::write(dir.path()).unwrap();
    let bytes = std::fs::read(dir.path().join("delivery.openapi.json")).unwrap();
    let delivery: Value = serde_json::from_slice(&bytes).unwrap();
    let schema = &delivery["components"]["schemas"]["Problem"];
    let listed: Vec<&str> = schema["properties"]["code"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|code| code.as_str().unwrap())
        .collect();
    assert_eq!(listed, refusal::codes().collect::<Vec<_>>());
    let required = schema["required"].as_array().unwrap();
    assert!(required.iter().any(|name| name == "code"));
    assert!(schema["properties"].get("retry_after").is_none());
}

#[tokio::test]
async fn a_revoked_agent_and_a_stale_epoch_are_two_codes() {
    let cell = TestCell::start().await;
    let (sponsor, agent, mut group) = agent_in_a_group(&cell).await;
    let path = format!("/v1/agents/{}", agent.agent_id);
    let revoked = sponsor.signed(&cell, Method::DELETE, &path, None).await;
    assert_eq!(revoked.status, StatusCode::NO_CONTENT);
    let kept = group.commit(&cell, Vec::new(), &[]).await;
    let remove = Some("remove the revoked agent".to_owned());
    assert_eq!(
        refused(&kept),
        (409, "revoked_agent_in_group".to_owned(), remove)
    );

    let creator = TestClient::new_account(&cell).await;
    let mut group = TestGroup::create(&cell, &creator).await;
    let old = group.bearer();
    assert_eq!(
        group.commit(&cell, Vec::new(), &[]).await.status,
        StatusCode::OK
    );
    let stale = cell.send(stale_commit(&group, &old)).await;
    let ended = Some("another commit ended this epoch".to_owned());
    assert_eq!(refused(&stale), (409, "epoch_moved_on".to_owned(), ended));
    let message = with_token(&group, "messages", &old, Body::from("message"));
    let sent = cell.send(message).await;
    let moved = Some("a commit moved the group on".to_owned());
    assert_eq!(refused(&sent), (409, "group_moved_on".to_owned(), moved));
}

#[tokio::test]
async fn a_429_says_when_one_token_is_back() {
    let cell = TestCell::start_limited().await;
    for _ in 0..10 {
        TestClient::new_account(&cell).await;
    }
    let register = || async {
        let client = TestClient::generate();
        client
            .register(&cell, "/v1/accounts", &client.account_body())
            .await
    };
    let limited = register().await;
    assert_eq!(refused(&limited).0, 429);
    assert_eq!(refused(&limited).1, "rate_limited");
    assert_eq!(retry_after(&limited), "60");
    cell.advance(59);
    let limited = register().await;
    assert_eq!(refused(&limited).1, "rate_limited");
    assert_eq!(retry_after(&limited), "1");
    cell.advance(1);
    assert_eq!(register().await.status, StatusCode::CREATED);
}

#[tokio::test]
async fn axum_refusals_carry_the_code_of_their_status() {
    let cell = TestCell::start().await;
    let unknown = Request::get("/v1/nowhere").body(Body::empty()).unwrap();
    let response = cell.send(unknown).await;
    assert_eq!(refused(&response), (404, "not_found".to_owned(), None));

    let wrong = Request::put("/v1/accounts").body(Body::empty()).unwrap();
    let response = cell.send(wrong).await;
    assert_eq!(refused(&response).1, "method_not_allowed");
    assert!(response.headers.contains_key(header::ALLOW));

    // Signed, or the request is refused 401 before its body is looked at.
    let client = TestClient::generate();
    let shape = serde_json::json!({"identity_key": 1});
    let cases = [
        (not_json(&cell, &client).await, 400, "bad_request"),
        (
            without_type(&cell, &client).await,
            415,
            "unsupported_media_type",
        ),
        (
            client.register(&cell, "/v1/accounts", &shape).await,
            422,
            "invalid_json",
        ),
    ];
    for (response, status, code) in cases {
        let (got, got_code, detail) = refused(&response);
        assert_eq!((got, got_code.as_str()), (status, code));
        assert!(detail.is_some_and(|text| !text.is_empty()));
    }
}

/// A signed registration whose body is not JSON.
async fn not_json(cell: &TestCell, client: &TestClient) -> TestResponse {
    signed_raw(cell, client, b"not json", true).await
}

/// A signed registration of JSON without `Content-Type`.
async fn without_type(cell: &TestCell, client: &TestClient) -> TestResponse {
    signed_raw(cell, client, b"{}", false).await
}

async fn signed_raw(cell: &TestCell, client: &TestClient, body: &[u8], json: bool) -> TestResponse {
    let (keyid, nonce) = (client.key_id(), client.nonce(cell).await);
    let with = Signing {
        keyid: &keyid,
        nonce: &nonce,
        created: cell.clock.unix(),
    };
    let request = client.request(cell, Method::POST, "/v1/accounts", Some(body), &with);
    let (mut parts, body) = request.into_parts();
    if !json {
        parts.headers.remove(header::CONTENT_TYPE);
    }
    cell.send(Request::from_parts(parts, body)).await
}

#[tokio::test]
async fn a_forwarded_refusal_keeps_the_homes_code_and_wait() {
    let server = TestServer::start_pair_limited().await;
    let (home, other) = (&server.cells[0], &server.cells[1]);
    let creator = TestClient::new_account(home).await;
    let mut group = TestGroup::create(home, &creator).await;

    // A 409 of the home, through the other cell and directly.
    let old = group.bearer();
    assert_eq!(
        group.commit(home, Vec::new(), &[]).await.status,
        StatusCode::OK
    );
    let (body, _) = group.commit_body(Vec::new(), &[]);
    let path = format!("/v1/groups/{}/commits", group.group_id);
    let stale = |key: &str| {
        let mut request = post_json(&path, &body);
        let headers = request.headers_mut();
        let bearer = format!("Bearer {old}");
        headers.insert(header::AUTHORIZATION, bearer.parse().unwrap());
        headers.insert("idempotency-key", key.parse().unwrap());
        request
    };
    let relayed = other.send(stale("one")).await;
    let direct = home.send(stale("two")).await;
    assert_eq!(refused(&relayed).1, "epoch_moved_on");
    assert_eq!(relayed.body, direct.body);

    // The group's commits, used up through the other cell.
    let limited = loop {
        let response = group.commit(other, Vec::new(), &[]).await;
        if response.status != StatusCode::OK {
            break response;
        }
    };
    assert_eq!(refused(&limited).1, "rate_limited");
    let (body, _) = group.commit_body(Vec::new(), &[]);
    let key = b64url(&random_bytes(16));
    let direct = home.send(group.commit_request(&key, &body)).await;
    assert_eq!(direct.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(limited.body, direct.body);
    assert_eq!(retry_after(&limited), retry_after(&direct));
    assert_eq!(retry_after(&direct), "30");
}

#[tokio::test]
async fn a_place_refusal_says_one_second() {
    let cell = TestCell::start().await;
    let (client, mailbox_id) = device_with(&cell, 0).await;
    let _held: Vec<_> = (0..MAX_BODIES)
        .map(|_| {
            let reader = reader(&client, mailbox_id);
            open_with(cell.state.clone(), reader, None, true, PING_EVERY).unwrap()
        })
        .collect();
    let response = open(&cell, &client, "").await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers()[header::RETRY_AFTER], "1");
    let bytes = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["code"], "too_many_streams");
}
