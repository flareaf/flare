//! What a cell that is not the directory relays of the directory's own
//! refusals (docs/guidelines/cells.md C6, C7; ARCHITECTURE.md §6): the
//! directory's 429 to a handle lookup is the asker's own, with the
//! directory's `Retry-After`, or a second when it gives none.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::http::{Method, StatusCode, header};
use flare_server::auth::tokens::b64;
use flare_server::refusal;
use serde_json::json;
use support::TestCell;
use support::cells::{Answer, StubPeer, cell_listing};
use support::client::{TestClient, b64url, random_bytes};
use support::peer::home_path;

const PEER: &str = "dir.test";

/// A cell whose directory is the stub `dir`, and an account on it whose
/// home the stub records.
async fn asker_under(dir: &StubPeer) -> (TestCell, TestClient) {
    let cell = cell_listing(&[dir.entry()], &[("FLARE_DIRECTORY", dir.host.clone())]).await;
    let mut client = TestClient::generate();
    let key = b64(client.identity.verifying_key().as_bytes());
    dir.answer(
        Method::PUT,
        &home_path(&key),
        Answer::status(StatusCode::NO_CONTENT),
    );
    let made = client
        .register(&cell, "/v1/accounts", &client.account_body())
        .await;
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.body);
    client.device_id = Some(made.json()["device_id"].as_str().unwrap().to_owned());
    (cell, client)
}

#[tokio::test]
async fn the_directorys_429_is_the_askers_with_its_retry_after() {
    let dir = StubPeer::start(PEER, 1).await;
    let (cell, asker) = asker_under(&dir).await;
    for (header_value, expected) in [(Some("7"), "7"), (None, "1")] {
        let mut limited = Answer::problem(StatusCode::TOO_MANY_REQUESTS, refusal::RATE_LIMITED);
        if let Some(value) = header_value {
            limited.headers.push(("retry-after", value.to_owned()));
        }
        dir.answer(Method::GET, "/v1/handles/sam", limited);
        let body = json!({"handle": "sam", "sealed": b64url(&random_bytes(512))});
        let asked = asker
            .signed(&cell, Method::POST, "/v1/requests", Some(body))
            .await;
        assert_eq!(asked.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(asked.json()["code"], "rate_limited");
        assert_eq!(asked.headers[header::RETRY_AFTER], expected);
    }
}
