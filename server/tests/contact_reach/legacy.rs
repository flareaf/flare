//! Retiring a single-device (F1) grant (docs/guidelines/keys.md K3, K4):
//! exactly the grant named by selector and secret hash is retired, a late
//! registration of a retired selector is refused, revoking an existing
//! grant never fails on capacity, and every answer is `no-store`.

use axum::body::Body;
use axum::http::{Method, Request, header};
use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};

use super::support::client::b64url;
use super::{
    MAX_REACH_SLOTS, StatusCode, TestCell, TestClient, changed, claim, get, json, mint, previous,
    put, refused, register, register_response, slot, state,
};

fn revoke_retiring(selector: &str) -> serde_json::Value {
    json!({"action": "revoke", "generation": 0, "previous": previous(selector)})
}

#[tokio::test]
async fn at_capacity_revoking_an_f1_grant_takes_no_slot() {
    let cell = TestCell::start().await;
    let owner = TestClient::new_account(&cell).await;
    register(&cell, &owner, "legacy", "many", None).await;
    register(&cell, &owner, "legacy-two", "many", None).await;
    let db = Connection::open(&cell.state.config.db).unwrap();
    let sql = "INSERT INTO contact_reach_usage (identity_key, slots, minted) VALUES (?1, ?2, 0)";
    let identity = owner.identity.verifying_key().to_bytes();
    db.execute(sql, params![identity, MAX_REACH_SLOTS]).unwrap();

    state(
        &put(&cell, &owner, &slot(20), revoke_retiring("legacy")).await,
        json!({"generation": 1, "status": "revoked"}),
    );
    assert_eq!(
        claim(&cell, "legacy").await.status,
        StatusCode::UNAUTHORIZED
    );
    // Only a revocation that deletes a real grant is exempt: a mint, or a
    // revocation that only reserves a selector, still takes a slot.
    let mut minting = mint(0, "fresh");
    minting["previous"] = previous("legacy-two");
    for body in [minting, revoke_retiring("never-registered")] {
        let answer = put(&cell, &owner, &slot(21), body).await;
        refused(&answer, StatusCode::UNPROCESSABLE_ENTITY, "reach_capacity");
    }
    assert_eq!(claim(&cell, "legacy-two").await.status, StatusCode::OK);
    register(&cell, &owner, "never-registered", "many", None).await;
}

#[tokio::test]
async fn a_retirement_fences_a_late_f1_registration_in_either_order() {
    let cell = TestCell::start().await;
    let owner = TestClient::new_account(&cell).await;
    let sibling = owner.add_device(&cell).await;

    // The retirement first: the registration still on its way is refused.
    state(
        &put(&cell, &sibling, &slot(30), revoke_retiring("late")).await,
        json!({"generation": 1, "status": "revoked"}),
    );
    let late = register_response(&cell, &owner, "late", "many", None).await;
    refused(&late, StatusCode::CONFLICT, "selector_taken");

    // The same on an existing slot, by `retire_legacy`.
    let live = json!({"generation": 1, "status": "live", "selector": "managed"});
    state(
        &put(&cell, &sibling, &slot(31), mint(0, "managed")).await,
        live.clone(),
    );
    let retire = |selector| json!({"action": "retire_legacy", "generation": 1, "previous": previous(selector)});
    state(
        &put(&cell, &sibling, &slot(31), retire("late-two")).await,
        live.clone(),
    );
    let late = register_response(&cell, &owner, "late-two", "many", None).await;
    refused(&late, StatusCode::CONFLICT, "selector_taken");
    changed(&put(&cell, &owner, &slot(31), retire("another")).await);
    state(
        &put(&cell, &owner, &slot(31), retire("late-two")).await,
        live,
    );

    // The registration first: the retirement deletes it.
    register(&cell, &owner, "early", "many", None).await;
    assert_eq!(claim(&cell, "early").await.status, StatusCode::OK);
    let mut body = mint(0, "managed-two");
    body["previous"] = previous("early");
    assert_eq!(
        put(&cell, &sibling, &slot(32), body).await.status,
        StatusCode::OK
    );
    assert_eq!(claim(&cell, "early").await.status, StatusCode::UNAUTHORIZED);
    let again = register_response(&cell, &owner, "early", "many", None).await;
    refused(&again, StatusCode::CONFLICT, "selector_taken");
}

#[tokio::test]
async fn a_grant_the_account_does_not_hold_stays_live_and_is_fenced() {
    let cell = TestCell::start().await;
    let owner = TestClient::new_account(&cell).await;
    let other_hash = b64url(&Sha256::digest(b"other-secret"));
    let body = json!({"selector": "reused", "secret_hash": other_hash, "uses": "many"});
    let registered = owner
        .signed(&cell, Method::POST, "/v1/contact-tokens", Some(body))
        .await;
    assert_eq!(registered.status, StatusCode::CREATED);

    let path = slot(40);
    let revoked = json!({"generation": 1, "status": "revoked"});
    state(
        &put(&cell, &owner, &path, revoke_retiring("reused")).await,
        revoked.clone(),
    );
    let reused = format!("reused@{}/other-secret", cell.host);
    assert_eq!(cell.claim(&reused).await.status, StatusCode::OK);
    // Bound like any retirement: a retry answers, another grant is refused.
    let retire = |selector| json!({"action": "retire_legacy", "generation": 1, "previous": previous(selector)});
    state(&put(&cell, &owner, &path, retire("reused")).await, revoked);
    changed(&put(&cell, &owner, &path, retire("other")).await);
    // Once the replacement goes, the named F1 grant can never be registered.
    let deleted = owner
        .signed(&cell, Method::DELETE, "/v1/contact-tokens/reused", None)
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    let late = register_response(&cell, &owner, "reused", "many", None).await;
    refused(&late, StatusCode::CONFLICT, "selector_taken");

    // Another account's token is not this account's grant either.
    let stranger = TestClient::new_account(&cell).await;
    register(&cell, &stranger, "foreign", "many", None).await;
    state(
        &put(&cell, &owner, &slot(41), revoke_retiring("foreign")).await,
        json!({"generation": 1, "status": "revoked"}),
    );
    assert_eq!(claim(&cell, "foreign").await.status, StatusCode::OK);
}

#[tokio::test]
async fn reach_answers_are_never_stored_by_caches() {
    let cell = TestCell::start().await;
    let owner = TestClient::new_account(&cell).await;
    let path = slot(50);
    let minted = put(&cell, &owner, &path, mint(0, "cached")).await;
    let live = get(&cell, &owner, &path).await;
    let malformed = get(&cell, &owner, &format!("{path}A")).await;
    let conflict = put(&cell, &owner, &path, mint(0, "cached")).await;
    let request = Request::get(&path).body(Body::empty()).unwrap();
    let unsigned = cell.send(request).await;
    assert_eq!(live.status, StatusCode::OK);
    assert_eq!(unsigned.status, StatusCode::UNAUTHORIZED);
    for answer in [minted, live, malformed, conflict, unsigned] {
        assert_eq!(answer.headers[header::CACHE_CONTROL], "no-store");
    }
}

#[tokio::test]
async fn reach_rows_go_with_their_account() {
    let cell = TestCell::start().await;
    let db = Connection::open(&cell.state.config.db).unwrap();
    for table in ["contact_reach", "contact_reach_usage"] {
        let sql = "SELECT on_delete FROM pragma_foreign_key_list(?1) WHERE \"table\" = 'accounts'";
        let on_delete: String = db.query_row(sql, [table], |row| row.get(0)).unwrap();
        assert_eq!(on_delete, "CASCADE", "{table}");
    }
}
