//! Contact grant fences (docs/guidelines/keys.md K1–K4; ARCHITECTURE.md
//! D4, D5): an authenticated snapshot is not enough after device removal,
//! and durable allocation limits never prevent revoking an existing grant.

use flare_server::refusal;
use flare_server::store::StoreError;
use flare_server::store::keys::ContactTokenRow;
use flare_server::store::reach::{ReachAction, ReachChange};
use rusqlite::{Connection, params};

use super::{
    MAX_REACH_SLOTS, StatusCode, TestCell, TestClient, changed, claim, get, json, mint, previous,
    put, refused, register, register_response, slot, state,
};

#[tokio::test]
async fn an_in_flight_device_cannot_use_its_snapshot_after_removal() {
    let cell = TestCell::start().await;
    let owner = TestClient::new_account(&cell).await;
    let sibling = owner.add_device(&cell).await;
    let path = slot(5);
    let live = json!({"generation": 1, "status": "live", "selector": "managed"});
    state(
        &put(&cell, &sibling, &path, mint(0, "managed")).await,
        live.clone(),
    );
    let store = &cell.state.store;
    let caller = store
        .device_get(sibling.id().parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert!(caller.removed_at.is_none());
    let device = &caller.device_id;
    let identity = caller.identity_key;
    let db = Connection::open(&cell.state.config.db).unwrap();
    assert_eq!(
        db.execute(
            "UPDATE devices SET removed_at = ?1 WHERE device_id = ?2",
            params![cell.clock.unix(), sibling.id()]
        )
        .unwrap(),
        1
    );

    let slot = [5; 32];
    let now = cell.clock.unix();
    let read = store.contact_reach_get(device, identity, slot, now).await;
    assert!(matches!(read, Err(StoreError::Refused(refusal::SIGNATURE))));
    let revoke = ReachChange {
        generation: 1,
        previous: None,
        action: ReachAction::Revoke,
    };
    let remove = store
        .contact_reach_put(device, identity, slot, revoke, now)
        .await;
    assert!(matches!(
        remove,
        Err(StoreError::Refused(refusal::SIGNATURE))
    ));
    let delete = store
        .contact_token_delete(device, "managed".into(), identity, now)
        .await;
    assert!(matches!(
        delete,
        Err(StoreError::Refused(refusal::SIGNATURE))
    ));
    let register = store
        .contact_token_put(
            device,
            ContactTokenRow {
                selector: "stale-invite".into(),
                secret_hash: [0; 32],
                identity_key: identity,
                once: false,
                expires_at: None,
            },
            now,
        )
        .await;
    assert!(matches!(
        register,
        Err(StoreError::Refused(refusal::SIGNATURE))
    ));
    state(&get(&cell, &owner, &path).await, live);
    assert_eq!(claim(&cell, "managed").await.status, StatusCode::OK);
}

#[tokio::test]
async fn capacity_is_durable_account_scoped_and_allows_revocation() {
    let cell = TestCell::start().await;
    let owner = TestClient::new_account(&cell).await;
    let path = slot(5);
    state(
        &put(&cell, &owner, &path, mint(0, "initial")).await,
        json!({"generation": 1, "status": "live", "selector": "initial"}),
    );
    // Put the budget one mint and zero slots from its limit without making
    // 100,000 signed requests. Subsequent actions use the actual router.
    let db = Connection::open(&cell.state.config.db).unwrap();
    let sql = "UPDATE contact_reach_usage SET slots = ?1, minted = 99999 WHERE identity_key = ?2";
    assert_eq!(
        db.execute(
            sql,
            params![MAX_REACH_SLOTS, owner.identity.verifying_key().as_bytes()]
        )
        .unwrap(),
        1
    );
    let new_path = slot(6);
    let write = |action, generation| json!({"action": action, "generation": generation});
    refused(
        &put(&cell, &owner, &new_path, write("revoke", 0)).await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "reach_capacity",
    );
    state(
        &get(&cell, &owner, &new_path).await,
        json!({"generation": 0, "status": "ready"}),
    );
    let other = TestClient::new_account(&cell).await;
    state(
        &put(&cell, &other, &new_path, mint(0, "other")).await,
        json!({"generation": 1, "status": "live", "selector": "other"}),
    );

    for generation in [1, 4] {
        state(
            &put(&cell, &owner, &path, write("revoke", generation)).await,
            json!({"generation": generation + 1, "status": "revoked"}),
        );
        state(
            &put(&cell, &owner, &path, write("reopen", generation + 1)).await,
            json!({"generation": generation + 2, "status": "ready"}),
        );
        if generation == 1 {
            state(
                &put(&cell, &owner, &path, mint(3, "last-mint")).await,
                json!({"generation": 4, "status": "live", "selector": "last-mint"}),
            );
        }
    }
    refused(
        &put(&cell, &owner, &path, mint(6, "over-limit")).await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "reach_capacity",
    );
    state(
        &put(&cell, &owner, &path, write("revoke", 6)).await,
        json!({"generation": 7, "status": "revoked"}),
    );
    assert_eq!(
        claim(&cell, "last-mint").await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn late_legacy_retirement_keeps_the_siblings_grant_until_blocked() {
    let cell = TestCell::start().await;
    let incumbent = TestClient::new_account(&cell).await;
    let sibling = incumbent.add_device(&cell).await;
    register(&cell, &incumbent, "legacy", "many", None).await;
    register(&cell, &incumbent, "other-legacy", "many", None).await;
    let path = slot(7);
    let retire = |generation, selector| json!({"action": "retire_legacy", "generation": generation, "previous": previous(selector)});
    let send = |body| put(&cell, &incumbent, &path, body);
    changed(&send(retire(0, "legacy")).await);

    let live = json!({"generation": 1, "status": "live", "selector": "managed"});
    state(
        &put(&cell, &sibling, &path, mint(0, "managed")).await,
        live.clone(),
    );
    // The slot's own managed grant is not an F1 grant: refused, nothing bound.
    refused(
        &send(retire(1, "managed")).await,
        StatusCode::CONFLICT,
        "selector_taken",
    );
    assert_eq!(claim(&cell, "managed").await.status, StatusCode::OK);
    assert_eq!(claim(&cell, "legacy").await.status, StatusCode::OK);

    for _ in 0..2 {
        state(&send(retire(1, "legacy")).await, live.clone());
    }
    changed(&send(retire(1, "other-legacy")).await);
    assert_eq!(claim(&cell, "other-legacy").await.status, StatusCode::OK);
    assert_eq!(
        claim(&cell, "legacy").await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(claim(&cell, "managed").await.status, StatusCode::OK);

    let revoked = json!({"generation": 2, "status": "revoked"});
    let revoke = json!({"action": "revoke", "generation": 1});
    state(&put(&cell, &sibling, &path, revoke).await, revoked.clone());
    changed(&send(retire(1, "legacy")).await);
    state(&send(retire(2, "legacy")).await, revoked);
    for selector in ["legacy", "managed"] {
        assert_eq!(
            claim(&cell, selector).await.status,
            StatusCode::UNAUTHORIZED
        );
    }
    let reissue = register_response(&cell, &incumbent, "legacy", "many", None).await;
    refused(&reissue, StatusCode::CONFLICT, "selector_taken");
    let remint = put(&cell, &sibling, &slot(8), mint(0, "legacy")).await;
    refused(&remint, StatusCode::CONFLICT, "selector_taken");

    // A device can also discover the incumbent after the slot was removed.
    let other_path = slot(9);
    let removed = json!({"generation": 1, "status": "revoked"});
    let remove = json!({"action": "revoke", "generation": 0});
    state(
        &put(&cell, &sibling, &other_path, remove).await,
        removed.clone(),
    );
    state(
        &put(&cell, &incumbent, &other_path, retire(1, "other-legacy")).await,
        removed,
    );
    assert_eq!(
        claim(&cell, "other-legacy").await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn an_ended_credential_is_fenced_like_a_removed_device() {
    let cell = TestCell::start().await;
    let owner = TestClient::new_account(&cell).await;
    let sibling = owner.add_device(&cell).await;
    let path = slot(6);
    state(
        &put(&cell, &sibling, &path, mint(0, "managed")).await,
        json!({"generation": 1, "status": "live", "selector": "managed"}),
    );
    let store = &cell.state.store;
    let device = sibling.id().parse().unwrap();
    let identity = owner.identity.verifying_key().to_bytes();
    // The credential ends while its request waits for the writer.
    let now = cell.clock.unix();
    let db = Connection::open(&cell.state.config.db).unwrap();
    let sql = "UPDATE devices SET not_after = ?1 WHERE device_id = ?2";
    assert_eq!(db.execute(sql, params![now, sibling.id()]).unwrap(), 1);

    let read = store
        .contact_reach_get(&device, identity, [6; 32], now)
        .await;
    assert!(matches!(read, Err(StoreError::Refused(refusal::SIGNATURE))));
    let token = ContactTokenRow {
        selector: "ended-invite".into(),
        secret_hash: [0; 32],
        identity_key: identity,
        once: false,
        expires_at: None,
    };
    let register = store.contact_token_put(&device, token, now).await;
    assert!(matches!(
        register,
        Err(StoreError::Refused(refusal::SIGNATURE))
    ));
    let earlier = store
        .contact_reach_get(&device, identity, [6; 32], now - 1)
        .await;
    assert!(earlier.is_ok());
    assert_eq!(claim(&cell, "managed").await.status, StatusCode::OK);
}

#[tokio::test]
async fn an_acknowledged_revoke_orders_a_concurrent_reopen() {
    let cell = TestCell::start().await;
    let owner = TestClient::new_account(&cell).await;
    let sibling = owner.add_device(&cell).await;
    let path = slot(60);
    let write = |action, generation| json!({"action": action, "generation": generation});
    let at = |generation, status| json!({"generation": generation, "status": status});
    state(
        &put(&cell, &owner, &path, write("revoke", 0)).await,
        at(1, "revoked"),
    );
    // The sibling read the revoked slot at 1; the owner revokes again first.
    state(
        &put(&cell, &owner, &path, write("revoke", 1)).await,
        at(2, "revoked"),
    );
    changed(&put(&cell, &sibling, &path, write("reopen", 1)).await);
    // A retry of a revoke whose answer was lost settles from a read.
    changed(&put(&cell, &owner, &path, write("revoke", 1)).await);
    state(&get(&cell, &sibling, &path).await, at(2, "revoked"));
    // A reopen that lands first makes the stale revoke re-read instead.
    state(
        &put(&cell, &sibling, &path, write("reopen", 2)).await,
        at(3, "ready"),
    );
    changed(&put(&cell, &owner, &path, write("revoke", 2)).await);
}
