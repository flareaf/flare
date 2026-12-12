//! Account-wide contact grants (docs/guidelines/keys.md K1–K4;
//! ARCHITECTURE.md D4, §7): signed devices share one claimable grant per
//! slot without learning about anyone else's slots.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "contact_reach/fences.rs"]
mod fences;
#[path = "contact_reach/legacy.rs"]
mod legacy;
mod support;

use axum::http::{Method, StatusCode};
use flare_server::store::reach::MAX_REACH_SLOTS;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use support::client::{TestClient, b64url};
use support::{TestCell, TestResponse, refused};

const TOKENS: &str = "/v1/contact-tokens";
const SECRET: &str = "reach-secret";

fn slot(n: u8) -> String {
    format!("/v1/contact-reach/{}", b64url(&[n; 32]))
}

fn secret_hash() -> String {
    b64url(&Sha256::digest(SECRET.as_bytes()))
}

/// The F1 grant to retire: its selector and the hash of its secret.
fn previous(selector: &str) -> Value {
    json!({"selector": selector, "secret_hash": secret_hash()})
}

fn mint(generation: u64, selector: &str) -> Value {
    json!({"action": "mint", "generation": generation, "selector": selector,
           "secret_hash": secret_hash()})
}

async fn put(cell: &TestCell, device: &TestClient, slot: &str, body: Value) -> TestResponse {
    device.signed(cell, Method::PUT, slot, Some(body)).await
}

async fn get(cell: &TestCell, device: &TestClient, slot: &str) -> TestResponse {
    device.signed(cell, Method::GET, slot, None).await
}

async fn revoke(cell: &TestCell, device: &TestClient, selector: &str) -> TestResponse {
    let path = format!("{TOKENS}/{selector}");
    device.signed(cell, Method::DELETE, &path, None).await
}

async fn claim(cell: &TestCell, selector: &str) -> TestResponse {
    cell.claim(&format!("{selector}@{}/{SECRET}", cell.host))
        .await
}

async fn register(
    cell: &TestCell,
    device: &TestClient,
    selector: &str,
    uses: &str,
    expiry: Option<&str>,
) {
    let answer = register_response(cell, device, selector, uses, expiry).await;
    assert_eq!(answer.status, StatusCode::CREATED, "{:?}", answer.body);
}

async fn register_response(
    cell: &TestCell,
    device: &TestClient,
    selector: &str,
    uses: &str,
    expiry: Option<&str>,
) -> TestResponse {
    let body = json!({"selector": selector, "secret_hash": secret_hash(),
                     "uses": uses, "expires_at": expiry});
    device.signed(cell, Method::POST, TOKENS, Some(body)).await
}

fn state(answer: &TestResponse, expected: Value) {
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.body);
    assert_eq!(answer.json(), expected);
}

fn changed(answer: &TestResponse) {
    refused(answer, StatusCode::CONFLICT, "reach_changed");
}

#[tokio::test(flavor = "multi_thread")]
async fn one_same_account_device_wins_and_both_can_recover_the_grant() {
    let cell = TestCell::start().await;
    let first = TestClient::new_account(&cell).await;
    let second = first.add_device(&cell).await;
    let mut expected = first.publish_key_packages(&cell, 1).await;
    expected.extend(second.publish_key_packages(&cell, 1).await);
    expected.sort();
    let path = slot(1);
    state(
        &get(&cell, &first, &path).await,
        json!({"generation": 0, "status": "ready"}),
    );

    let (a, b) = tokio::join!(
        put(&cell, &first, &path, mint(0, "one")),
        put(&cell, &second, &path, mint(0, "two"))
    );
    let (won, lost, winner, loser) = if a.status == StatusCode::OK {
        (a, b, "one", "two")
    } else {
        (b, a, "two", "one")
    };
    let live = json!({"generation": 1, "status": "live", "selector": winner});
    state(&won, live.clone());
    changed(&lost);
    for device in [&first, &second] {
        state(&get(&cell, device, &path).await, live.clone());
    }
    changed(&put(&cell, &first, &path, mint(0, winner)).await);
    assert_eq!(claim(&cell, loser).await.status, StatusCode::UNAUTHORIZED);
    let mut actual = claim(&cell, winner).await.key_packages().unwrap();
    actual.sort();
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn revocation_and_reopening_never_revive_a_stale_grant() {
    let cell = TestCell::start().await;
    let first = TestClient::new_account(&cell).await;
    let second = first.add_device(&cell).await;
    let path = slot(2);
    let write = |action, generation| json!({"action": action, "generation": generation});
    let send = |body| put(&cell, &second, &path, body);

    changed(&send(write("reopen", 0)).await);
    assert_eq!(
        put(&cell, &first, &path, mint(0, "old")).await.status,
        StatusCode::OK
    );
    changed(&send(mint(1, "other")).await);
    let revoked = json!({"generation": 2, "status": "revoked"});
    state(&send(write("revoke", 1)).await, revoked);
    assert_eq!(claim(&cell, "old").await.status, StatusCode::UNAUTHORIZED);
    changed(&send(mint(2, "new")).await);
    state(
        &send(write("reopen", 2)).await,
        json!({"generation": 3, "status": "ready"}),
    );
    changed(&send(mint(0, "old")).await);
    refused(
        &send(mint(3, "old")).await,
        StatusCode::CONFLICT,
        "selector_taken",
    );
    changed(&send(write("revoke", 1)).await);
    changed(&send(write("reopen", 3)).await);
    state(
        &get(&cell, &first, &path).await,
        json!({"generation": 3, "status": "ready"}),
    );
    state(
        &send(mint(3, "new")).await,
        json!({"generation": 4, "status": "live", "selector": "new"}),
    );
    assert_eq!(claim(&cell, "new").await.status, StatusCode::OK);
    let revoked = json!({"generation": 5, "status": "revoked"});
    state(&send(write("revoke", 4)).await, revoked);
    assert_eq!(claim(&cell, "new").await.status, StatusCode::UNAUTHORIZED);
    changed(&send(mint(5, "other")).await);
    // Whether to reopen is the account's devices' business, never the
    // cell's: it does not know a block from a removal.
    state(
        &send(write("reopen", 5)).await,
        json!({"generation": 6, "status": "ready"}),
    );
    for retired in ["old", "new"] {
        let answer = send(mint(6, retired)).await;
        refused(&answer, StatusCode::CONFLICT, "selector_taken");
    }
}

#[tokio::test]
async fn legacy_migration_is_atomic_and_retires_only_an_unbound_owned_many_token() {
    let cell = TestCell::start().await;
    let owner = TestClient::new_account(&cell).await;
    let sibling = owner.add_device(&cell).await;
    let stranger = TestClient::new_account(&cell).await;
    register(&cell, &owner, "legacy", "many", None).await;
    register(&cell, &owner, "legacy-once", "once", None).await;
    register(
        &cell,
        &owner,
        "legacy-expiring",
        "many",
        Some("2026-01-02T00:00:00Z"),
    )
    .await;
    register(&cell, &stranger, "foreign", "many", None).await;
    assert_eq!(
        put(&cell, &owner, &slot(1), mint(0, "managed"))
            .await
            .status,
        StatusCode::OK
    );

    let path = slot(2);
    let move_legacy = |selector| {
        let mut body = mint(0, selector);
        body["previous"] = previous("legacy");
        body
    };
    for taken in ["foreign", "managed", "legacy"] {
        let collision = put(&cell, &sibling, &path, move_legacy(taken)).await;
        refused(&collision, StatusCode::CONFLICT, "selector_taken");
    }
    assert_eq!(claim(&cell, "legacy").await.status, StatusCode::OK);
    state(
        &put(&cell, &sibling, &path, move_legacy("new")).await,
        json!({"generation": 1, "status": "live", "selector": "new"}),
    );
    assert_eq!(
        claim(&cell, "legacy").await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(claim(&cell, "new").await.status, StatusCode::OK);
    let retry = json!({"action": "retire_legacy", "generation": 1, "previous": previous("legacy")});
    state(
        &put(&cell, &owner, &path, retry).await,
        json!({"generation": 1, "status": "live", "selector": "new"}),
    );
    for device in [&owner, &stranger] {
        let answer = register_response(&cell, device, "legacy", "many", None).await;
        refused(&answer, StatusCode::CONFLICT, "selector_taken");
    }
    let answer = put(&cell, &owner, &slot(8), mint(0, "legacy")).await;
    refused(&answer, StatusCode::CONFLICT, "selector_taken");
    changed(&put(&cell, &sibling, &path, move_legacy("new")).await);
    changed(
        &put(
            &cell,
            &sibling,
            &path,
            json!({"action": "revoke", "generation": 1, "previous": previous("legacy")}),
        )
        .await,
    );
    assert_eq!(
        claim(&cell, "legacy").await.status,
        StatusCode::UNAUTHORIZED
    );

    // The account's own live token with that hash is not an F1 grant: it
    // stays live, and nothing is retired or reserved.
    for (i, ineligible) in ["legacy-once", "legacy-expiring", "managed"]
        .into_iter()
        .enumerate()
    {
        let path = slot(10 + u8::try_from(i).unwrap());
        let body = json!({"action": "revoke", "generation": 0, "previous": previous(ineligible)});
        let answer = put(&cell, &owner, &path, body).await;
        refused(&answer, StatusCode::CONFLICT, "selector_taken");
        assert_eq!(claim(&cell, ineligible).await.status, StatusCode::OK);
    }
    let ordinary = "legacy-expiring";
    assert_eq!(
        revoke(&cell, &owner, ordinary).await.status,
        StatusCode::NO_CONTENT
    );
    register(&cell, &owner, ordinary, "many", None).await;
    assert_eq!(claim(&cell, ordinary).await.status, StatusCode::OK);
}

#[tokio::test]
async fn regular_delete_is_account_scoped_and_keeps_the_managed_tombstone() {
    let cell = TestCell::start().await;
    let owner = TestClient::new_account(&cell).await;
    let sibling = owner.add_device(&cell).await;
    let stranger = TestClient::new_account(&cell).await;
    let path = slot(1);
    let live = json!({"generation": 1, "status": "live", "selector": "managed"});
    state(
        &put(&cell, &owner, &path, mint(0, "managed")).await,
        live.clone(),
    );
    state(
        &get(&cell, &stranger, &path).await,
        json!({"generation": 0, "status": "ready"}),
    );
    refused(
        &put(&cell, &stranger, &path, mint(0, "managed")).await,
        StatusCode::CONFLICT,
        "selector_taken",
    );
    let attempt = json!({"action": "revoke", "generation": 0, "previous": previous("managed")});
    state(
        &put(&cell, &stranger, &path, attempt).await,
        json!({"generation": 1, "status": "revoked"}),
    );
    assert_eq!(
        revoke(&cell, &stranger, "managed").await.status,
        StatusCode::NO_CONTENT
    );
    state(&get(&cell, &owner, &path).await, live);
    assert_eq!(claim(&cell, "managed").await.status, StatusCode::OK);

    for _ in 0..2 {
        assert_eq!(
            revoke(&cell, &sibling, "managed").await.status,
            StatusCode::NO_CONTENT
        );
        state(
            &get(&cell, &owner, &path).await,
            json!({"generation": 2, "status": "revoked"}),
        );
    }
    assert_eq!(
        claim(&cell, "managed").await.status,
        StatusCode::UNAUTHORIZED
    );
    changed(&put(&cell, &sibling, &path, mint(0, "managed")).await);
    let answer = register_response(&cell, &sibling, "managed", "many", None).await;
    refused(&answer, StatusCode::CONFLICT, "selector_taken");
}

#[tokio::test]
async fn slots_are_canonical_and_agents_cannot_read_or_mutate_them() {
    let cell = TestCell::start().await;
    let owner = TestClient::new_account(&cell).await;
    let agent = owner.store_agent(&cell, None).await;
    let path = slot(0);
    let noncanonical = format!("{}B", &path[..path.len() - 1]);
    for invalid in [format!("{path}="), format!("{path}A"), noncanonical] {
        refused(
            &get(&cell, &owner, &invalid).await,
            StatusCode::UNPROCESSABLE_ENTITY,
            "reach_slot",
        );
    }
    refused(
        &put(
            &cell,
            &owner,
            &format!("{path}A"),
            mint(0, "valid-selector"),
        )
        .await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "reach_slot",
    );
    let bad_previous = json!({"action": "revoke", "generation": 0,
                              "previous": {"selector": "bad selector", "secret_hash": secret_hash()}});
    refused(
        &put(&cell, &owner, &path, bad_previous).await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "selector",
    );
    let bad_previous_hash = json!({"action": "revoke", "generation": 0,
                                   "previous": {"selector": "valid", "secret_hash": "AA"}});
    refused(
        &put(&cell, &owner, &path, bad_previous_hash).await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "secret_hash",
    );
    let bare_previous = json!({"action": "revoke", "generation": 0, "previous": "legacy"});
    assert_eq!(
        put(&cell, &owner, &path, bare_previous).await.status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let bad_selector = mint(0, "invalid selector");
    refused(
        &put(&cell, &owner, &path, bad_selector).await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "selector",
    );
    let mut bad_hash = mint(0, "valid-selector");
    bad_hash["secret_hash"] = json!("AA");
    refused(
        &put(&cell, &owner, &path, bad_hash).await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "secret_hash",
    );
    assert_eq!(
        get(&cell, &agent, &path).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        put(&cell, &agent, &path, mint(0, "agent")).await.status,
        StatusCode::FORBIDDEN
    );
    state(
        &get(&cell, &owner, &path).await,
        json!({"generation": 0, "status": "ready"}),
    );
}
