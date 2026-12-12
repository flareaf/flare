//! What a peer's hand-off may carry and how often (docs/guidelines/cells.md
//! C11; delivery.md D20; ARCHITECTURE.md §7): one item, each list of
//! references one a commit could have made, and a rate per peer that
//! `cell_home_set` shares. The test signs as `cells[1]` and posts to
//! `cells[0]`, the directory.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use flare_server::address::GroupId;
use flare_server::ratelimit::Class;
use serde_json::{Value, json};
use support::TestResponse;
use support::client::{b64url, random_bytes};
use support::peer::home_path;
use support::server::{HOSTS, TestServer};

const PATH: &str = "/v1/cells/handoffs";

/// `body` posted to `path` on cell 0, signed by cell 1.
async fn post(server: &TestServer, path: &str, body: &Value) -> TestResponse {
    let request = Request::post(path)
        .header(header::CONTENT_TYPE, "application/json")
        .header("idempotency-key", b64url(&random_bytes(16)))
        .body(Body::from(serde_json::to_vec(body).unwrap()))
        .unwrap();
    server.cells[0]
        .send(server.sign_as(1, 0, request).await)
        .await
}

/// `count` references at cell 0, each `len` bytes long.
fn refs(count: usize, len: usize) -> Vec<String> {
    let host = format!("@{}", HOSTS[0]);
    (0..count)
        .map(|i| format!("{i:0>width$}{host}", width = len - host.len()))
        .collect()
}

fn item(refs: &[String]) -> Value {
    json!({"member_refs": refs, "kind": "message", "ciphertext": b64url(b"m")})
}

#[tokio::test]
async fn a_hand_off_beyond_what_a_commit_makes_is_422() {
    let server = TestServer::start_pair().await;
    let group = GroupId::new(HOSTS[1]).unwrap().to_string();
    let one = refs(1, 40);
    let twice = vec![one[0].clone(), one[0].clone()];
    let refused = [
        json!({"group_id": group, "items": [item(&one), item(&refs(1, 41))]}),
        json!({"group_id": group, "items": [item(&refs(1001, 40))]}),
        json!({"group_id": group, "items": [item(&twice)]}),
        json!({"group_id": group, "items": [item(&refs(1, 301))]}),
        json!({"group_id": group, "notice": {"kind": "left", "member_refs": twice}}),
    ];
    for body in &refused {
        let answer = post(&server, PATH, body).await;
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(answer.json()["detail"], "hand-off beyond its bounds");
    }
    // At the bounds, taken: they name no mailbox here, and are dropped.
    let taken = [
        json!({"group_id": group, "items": [item(&refs(1000, 40))]}),
        json!({"group_id": group, "items": [item(&refs(1, 300))]}),
    ];
    for body in &taken {
        let answer = post(&server, PATH, body).await;
        assert_eq!(answer.status, StatusCode::ACCEPTED);
    }
    server.stop().await;
}

#[tokio::test]
async fn a_peer_past_its_hand_off_rate_is_429_for_hand_offs_and_homes() {
    let mut server = TestServer::start_pair().await;
    server.cells[0].limit(Class::PeerHandoff, 3, 1);
    let group = GroupId::new(HOSTS[1]).unwrap().to_string();
    let left = json!({"group_id": group, "notice": {"kind": "left", "member_refs": refs(1, 40)}});
    for _ in 0..3 {
        assert_eq!(
            post(&server, PATH, &left).await.status,
            StatusCode::ACCEPTED
        );
    }
    let late = post(&server, PATH, &left).await;
    assert_eq!(late.status, StatusCode::TOO_MANY_REQUESTS);
    let home = home_path(&b64url(&random_bytes(32)));
    let request = Request::put(home)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({"home": HOSTS[1]}).to_string()))
        .unwrap();
    let signed = server.sign_as(1, 0, request).await;
    let recorded = server.cells[0].send(signed).await;
    assert_eq!(recorded.status, StatusCode::TOO_MANY_REQUESTS);
    server.stop().await;
}
