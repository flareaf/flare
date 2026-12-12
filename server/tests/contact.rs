//! Contact tokens on a cell (docs/guidelines/keys.md K3, K4;
//! docs/guidelines/cells.md C2; ARCHITECTURE.md D4): what registers one,
//! what spends, resets and ends it, and that every token the cell does not
//! accept gets the same 401.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use flare_server::auth::tokens::{b64, sha256};
use flare_server::store::StoreError;
use flare_server::sweeper;
use serde_json::{Value, json};
use support::client::TestClient;
use support::{TestCell, TestResponse};

const CLAIM: &str = "/v1/key-packages/claim";
const TOKENS: &str = "/v1/contact-tokens";

/// The key packages a claim with `token` gets, or the status that refused
/// it.
async fn claim(cell: &TestCell, token: &str) -> Result<Vec<Vec<u8>>, StatusCode> {
    cell.claim(token).await.key_packages()
}

async fn register(cell: &TestCell, client: &TestClient, body: Value) -> TestResponse {
    client.signed(cell, Method::POST, TOKENS, Some(body)).await
}

/// The body that registers a `many` token with this selector and secret.
fn token_body(selector: &str, secret: &str) -> Value {
    let secret_hash = b64(&sha256(secret.as_bytes()));
    json!({"selector": selector, "secret_hash": secret_hash, "uses": "many"})
}

async fn reset(cell: &TestCell, client: &TestClient, token: &str) -> StatusCode {
    let selector = token.split('@').next().unwrap();
    let path = format!("{TOKENS}/{selector}");
    let response = client.signed(cell, Method::DELETE, &path, None).await;
    response.status
}

#[tokio::test]
async fn once_token_is_spent_by_its_first_claim() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let packages = client.publish_key_packages(&cell, 2).await;
    let token = client.invite_once(&cell).await;
    assert_eq!(claim(&cell, &token).await, Ok(vec![packages[0].clone()]));
    assert_eq!(claim(&cell, &token).await, Err(StatusCode::UNAUTHORIZED));
}

#[tokio::test]
async fn a_reset_token_is_401() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let token = client.invite(&cell).await;
    assert!(claim(&cell, &token).await.is_ok());
    assert_eq!(reset(&cell, &client, &token).await, StatusCode::NO_CONTENT);
    assert_eq!(claim(&cell, &token).await, Err(StatusCode::UNAUTHORIZED));
}

#[tokio::test]
async fn resetting_another_accounts_token_changes_nothing() {
    let cell = TestCell::start().await;
    let owner = TestClient::new_account(&cell).await;
    let stranger = TestClient::new_account(&cell).await;
    let token = owner.invite(&cell).await;
    // The stranger is answered as the owner would be, and learns nothing.
    assert_eq!(
        reset(&cell, &stranger, &token).await,
        StatusCode::NO_CONTENT
    );
    assert!(claim(&cell, &token).await.is_ok());
}

#[tokio::test]
async fn an_expired_token_is_401() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let mut body = token_body("invite", "secret");
    body["expires_at"] = json!("2026-01-01T00:01:00Z");
    let registered = register(&cell, &client, body).await;
    assert_eq!(registered.status, StatusCode::CREATED);
    let token = "invite@cell.test/secret";
    cell.advance(59);
    assert!(claim(&cell, token).await.is_ok());
    cell.advance(1);
    assert_eq!(claim(&cell, token).await, Err(StatusCode::UNAUTHORIZED));
}

#[tokio::test]
async fn a_wrong_secret_is_401() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let token = client.invite(&cell).await;
    let (address, _) = token.split_once('/').unwrap();
    for wrong in [format!("{token}x"), format!("{address}/")] {
        assert_eq!(claim(&cell, &wrong).await, Err(StatusCode::UNAUTHORIZED));
    }
    assert!(claim(&cell, &token).await.is_ok());
}

#[tokio::test]
async fn a_token_for_another_host_is_401() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let token = client.invite(&cell).await;
    let elsewhere = token.replace("@cell.test/", "@other.test/");
    assert_eq!(
        claim(&cell, &elsewhere).await,
        Err(StatusCode::UNAUTHORIZED)
    );
}

#[tokio::test]
async fn a_malformed_token_is_401() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let token = client.invite(&cell).await;
    let (address, secret) = token.split_once('/').unwrap();
    let selector = address.split('@').next().unwrap();
    let no_host = format!("{selector}/{secret}");
    let no_selector = format!("@cell.test/{secret}");
    for text in [address, no_host.as_str(), no_selector.as_str(), secret, ""] {
        assert_eq!(claim(&cell, text).await, Err(StatusCode::UNAUTHORIZED));
    }

    // Another scheme, and a header sent twice: neither is read as a token,
    // and neither falls through to the signature.
    let with = |values: &[String]| {
        let mut request = Request::post(CLAIM);
        for value in values {
            request = request.header(header::AUTHORIZATION, value);
        }
        request.body(Body::empty()).unwrap()
    };
    let basic = cell.send(with(&[format!("Basic {token}")])).await;
    assert_eq!(basic.status, StatusCode::UNAUTHORIZED);
    assert_eq!(basic.json()["detail"], "contact token");
    let bearer = format!("Bearer {token}");
    let twice = cell.send(with(&[bearer.clone(), bearer])).await;
    assert_eq!(twice.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_duplicate_selector_is_409() {
    let cell = TestCell::start().await;
    let owner = TestClient::new_account(&cell).await;
    let other = TestClient::new_account(&cell).await;
    let first = register(&cell, &owner, token_body("invite", "one")).await;
    assert_eq!(first.status, StatusCode::CREATED);
    for client in [&owner, &other] {
        let again = register(&cell, client, token_body("invite", "two")).await;
        assert_eq!(again.status, StatusCode::CONFLICT);
    }
    // The first registration stands, with its own secret.
    assert!(claim(&cell, "invite@cell.test/one").await.is_ok());
    let second = claim(&cell, "invite@cell.test/two").await;
    assert_eq!(second, Err(StatusCode::UNAUTHORIZED));
}

#[tokio::test]
async fn a_bad_selector_hash_or_expiry_is_422() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let with = |field: &str, value: Value| {
        let mut body = token_body("invite", "secret");
        body[field] = value;
        body
    };
    let bodies = [
        (with("selector", json!("has space")), "selector"),
        (with("secret_hash", json!(b64(&[0u8; 31]))), "secret hash"),
        // The moment the cell's clock is at is not in the future.
        (
            with("expires_at", json!("2026-01-01T00:00:00Z")),
            "expires_at",
        ),
        (with("expires_at", json!("tomorrow")), "expires_at"),
    ];
    for (body, detail) in bodies {
        let refused = register(&cell, &client, body).await;
        assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(refused.json()["detail"], detail);
    }
}

/// The body that registers a `once` token with the selector `invite`.
fn once_body(secret: &str) -> Value {
    let mut body = token_body("invite", secret);
    body["uses"] = json!("once");
    body
}

#[tokio::test]
async fn a_once_token_that_hands_out_nothing_is_not_spent() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let token = client.invite_once(&cell).await;
    // The account has published nothing yet: the invite is still good.
    for _ in 0..2 {
        assert_eq!(claim(&cell, &token).await, Ok(Vec::new()));
    }
    let packages = client.publish_key_packages(&cell, 1).await;
    assert_eq!(claim(&cell, &token).await, Ok(packages));
    assert_eq!(claim(&cell, &token).await, Err(StatusCode::UNAUTHORIZED));
}

#[tokio::test(flavor = "multi_thread")]
async fn claims_at_once_spend_a_once_token_once() {
    let cell = Arc::new(TestCell::start().await);
    let client = TestClient::new_account(&cell).await;
    let published = client.publish_key_packages(&cell, 8).await;
    let token = client.invite_once(&cell).await;
    let claims: Vec<_> = (0..8)
        .map(|_| {
            let (cell, token) = (cell.clone(), token.clone());
            tokio::spawn(async move { claim(&cell, &token).await })
        })
        .collect();
    let mut answers = Vec::new();
    for claim in claims {
        answers.push(claim.await.unwrap());
    }
    let (won, refused): (Vec<_>, Vec<_>) = answers.into_iter().partition(Result::is_ok);
    assert_eq!(won, [Ok(vec![published[0].clone()])]);
    assert_eq!(refused, vec![Err(StatusCode::UNAUTHORIZED); 7]);
}

#[tokio::test]
async fn a_spent_token_frees_its_selector() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    client.publish_key_packages(&cell, 2).await;
    let first = register(&cell, &client, once_body("one")).await;
    assert_eq!(first.status, StatusCode::CREATED);
    assert!(claim(&cell, "invite@cell.test/one").await.is_ok());
    // Spent, the token is gone, and with it the hold on its selector.
    let store = &cell.state.store;
    let row = store.contact_token_get("invite".to_owned()).await.unwrap();
    assert!(row.is_none());
    let second = register(&cell, &client, once_body("two")).await;
    assert_eq!(second.status, StatusCode::CREATED);
    let old = claim(&cell, "invite@cell.test/one").await;
    assert_eq!(old, Err(StatusCode::UNAUTHORIZED));
    assert!(claim(&cell, "invite@cell.test/two").await.is_ok());
}

#[tokio::test]
async fn a_claim_spends_the_token_whose_secret_was_shown() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let packages = client.publish_key_packages(&cell, 1).await;
    let registered = register(&cell, &client, once_body("secret")).await;
    assert_eq!(registered.status, StatusCode::CREATED);
    let (store, now) = (&cell.state.store, cell.clock.unix());
    // A selector alone names no token: reset and registered again between
    // a caller's proof and its claim, it is a token nobody proved.
    let selector = || "invite".to_owned();
    let unproved = store.key_packages_claim(selector(), sha256(b"another"), now);
    assert!(matches!(unproved.await, Err(StoreError::NotFound)));
    let proved = store.key_packages_claim(selector(), sha256(b"secret"), now);
    let (identity_key, claimed) = proved.await.unwrap();
    assert_eq!(claimed, packages);
    assert_eq!(identity_key, client.identity.verifying_key().to_bytes());
}

#[tokio::test]
async fn the_sweeper_deletes_ended_tokens() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let mut ending = token_body("ending", "secret");
    ending["expires_at"] = json!("2026-01-01T00:01:00Z");
    for body in [ending, token_body("lasting", "secret")] {
        let registered = register(&cell, &client, body).await;
        assert_eq!(registered.status, StatusCode::CREATED);
    }
    let swept = || async {
        let results = sweeper::run_once(&cell.state).await;
        let tokens = results
            .into_iter()
            .find(|(job, _)| *job == "contact_tokens");
        tokens.unwrap().1.unwrap()
    };
    cell.advance(59);
    assert_eq!(swept().await, 0);
    cell.advance(1);
    assert_eq!(swept().await, 1);
    let store = &cell.state.store;
    let held = |selector: &str| store.contact_token_get(selector.to_owned());
    assert!(held("ending").await.unwrap().is_none());
    assert!(held("lasting").await.unwrap().is_some());
}

#[tokio::test]
async fn an_agent_registers_and_resets_no_token() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let agent = sponsor.store_agent(&cell, None).await;
    let refused = register(&cell, &agent, token_body("invite", "secret")).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    // Nor does it reset its sponsor's.
    let token = sponsor.invite(&cell).await;
    assert_eq!(reset(&cell, &agent, &token).await, StatusCode::FORBIDDEN);
    assert!(claim(&cell, &token).await.is_ok());
}
