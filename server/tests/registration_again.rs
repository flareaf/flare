//! A registration sent again (docs/guidelines/keys.md K1, K2): the holder
//! of the device key is answered with the device it already has, and nobody
//! else is.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::http::{Method, StatusCode};
use serde_json::{Value, json};
use support::client::{TestClient, b64url, random_bytes};
use support::{TestCell, TestResponse};

const ACCOUNTS: &str = "/v1/accounts";
const DEVICES: &str = "/v1/devices";

/// The device ids `client`'s account lists.
async fn listed(cell: &TestCell, client: &TestClient) -> Vec<String> {
    let response = client.signed(cell, Method::GET, DEVICES, None).await;
    assert_eq!(response.status, StatusCode::OK);
    let devices = response.json();
    let ids = devices.as_array().unwrap().iter();
    ids.map(|device| device["device_id"].as_str().unwrap().to_owned())
        .collect()
}

/// Takes the id a registration was answered with.
fn joined(client: &mut TestClient, response: &TestResponse) {
    let device_id = response.json()["device_id"].as_str().unwrap().to_owned();
    client.device_id = Some(device_id);
}

/// Another device of `of`'s account, not registered yet.
fn sibling(of: &TestClient) -> TestClient {
    TestClient {
        identity: of.identity.clone(),
        ..TestClient::generate()
    }
}

/// What `by` is told when it removes the device with `device_id`.
async fn remove(cell: &TestCell, by: &TestClient, device_id: &str) -> StatusCode {
    let path = format!("{DEVICES}/{device_id}");
    by.signed(cell, Method::DELETE, &path, None).await.status
}

#[tokio::test]
async fn a_retried_account_creation_answers_the_same_device() {
    let cell = TestCell::start().await;
    let mut client = TestClient::generate();
    let body = client.account_body();
    let first = client.register(&cell, ACCOUNTS, &body).await;
    assert_eq!(first.status, StatusCode::CREATED);
    joined(&mut client, &first);
    let mailbox_id = client.mailbox_id(&cell).await;

    let again = client.register(&cell, ACCOUNTS, &body).await;
    assert_eq!(again.status, StatusCode::OK);
    assert_eq!(again.json()["device_id"], first.json()["device_id"]);
    assert_eq!(again.json()["credential"], first.json()["credential"]);
    assert_eq!(listed(&cell, &client).await, [client.id()]);
    // The retry made no mailbox: the next one made is the next number.
    assert_eq!(client.mailbox_id(&cell).await, mailbox_id);
    let next = TestClient::new_account(&cell).await;
    assert_eq!(next.mailbox_id(&cell).await, mailbox_id + 1);
}

#[tokio::test]
async fn a_retried_device_add_answers_the_same_device() {
    let cell = TestCell::start().await;
    let first = TestClient::new_account(&cell).await;
    let mut second = sibling(&first);
    let body = second.device_body();
    let added = second.register(&cell, DEVICES, &body).await;
    assert_eq!(added.status, StatusCode::CREATED);
    joined(&mut second, &added);

    let again = second.register(&cell, DEVICES, &body).await;
    assert_eq!(again.status, StatusCode::OK);
    assert_eq!(again.json()["device_id"], added.json()["device_id"]);
    assert_eq!(listed(&cell, &first).await, [first.id(), second.id()]);
    let next = TestClient::new_account(&cell).await;
    let expected = second.mailbox_id(&cell).await + 1;
    assert_eq!(next.mailbox_id(&cell).await, expected);
}

#[tokio::test]
async fn a_retry_with_other_key_packages_stores_none() {
    let cell = TestCell::start().await;
    let with = |mut body: Value, at: &[&str], package: &[u8]| {
        let field = at.iter().fold(&mut body, |part, name| &mut part[*name]);
        field["key_packages"] = json!([b64url(package)]);
        body
    };
    // The first attempt stored its own package; the one sent again brings
    // another, and it is not kept.
    let mut client = TestClient::generate();
    let ours = random_bytes(64);
    let body = with(client.account_body(), &["device"], &ours);
    let first = client.register(&cell, ACCOUNTS, &body).await;
    assert_eq!(first.status, StatusCode::CREATED);
    joined(&mut client, &first);
    let body = with(client.account_body(), &["device"], &random_bytes(64));
    let again = client.register(&cell, ACCOUNTS, &body).await;
    assert_eq!(again.status, StatusCode::OK);

    let mut second = sibling(&client);
    let theirs = random_bytes(64);
    let body = with(second.device_body(), &[], &theirs);
    let added = second.register(&cell, DEVICES, &body).await;
    assert_eq!(added.status, StatusCode::CREATED);
    joined(&mut second, &added);
    let body = with(second.device_body(), &[], &random_bytes(64));
    let again = second.register(&cell, DEVICES, &body).await;
    assert_eq!(again.status, StatusCode::OK);

    // One package of each device, and then none.
    let token = client.invite(&cell).await;
    let claimed = cell.claim(&token).await.key_packages();
    assert_eq!(claimed, Ok(vec![ours, theirs]));
    assert_eq!(cell.claim(&token).await.key_packages(), Ok(Vec::new()));
}

#[tokio::test]
async fn a_retry_signed_by_another_key_is_401() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let stranger = TestClient::generate();
    let bodies = [
        (ACCOUNTS, client.account_body()),
        (DEVICES, client.device_body()),
    ];
    for (path, body) in bodies {
        // Under its own name, and under the name of the key it copied.
        for keyid in [stranger.key_id(), client.key_id()] {
            let response = stranger
                .signed_as(&cell, &keyid, Method::POST, path, Some(&body))
                .await;
            assert_eq!(response.status, StatusCode::UNAUTHORIZED);
            assert!(response.json().get("device_id").is_none());
        }
    }
}

#[tokio::test]
async fn another_device_key_for_a_registered_identity_is_409() {
    let cell = TestCell::start().await;
    let first = TestClient::new_account(&cell).await;
    // The account exists: a second device comes through `POST /v1/devices`.
    let mut second = sibling(&first);
    let response = second
        .register(&cell, ACCOUNTS, &second.account_body())
        .await;
    assert_eq!(response.status, StatusCode::CONFLICT);
    assert_eq!(listed(&cell, &first).await, [first.id()]);

    let added = second.register(&cell, DEVICES, &second.device_body()).await;
    assert_eq!(added.status, StatusCode::CREATED);
    joined(&mut second, &added);
    assert_eq!(listed(&cell, &first).await, [first.id(), second.id()]);
}

#[tokio::test]
async fn a_removed_devices_retry_is_409() {
    let cell = TestCell::start().await;
    let first = TestClient::new_account(&cell).await;
    let second = first.add_device(&cell).await;
    assert_eq!(
        remove(&cell, &first, second.id()).await,
        StatusCode::NO_CONTENT
    );
    // A removed device's key is never given back.
    let retried = second.register(&cell, DEVICES, &second.device_body()).await;
    assert_eq!(retried.status, StatusCode::CONFLICT);

    // Nor is the key of the device that made the account.
    let third = first.add_device(&cell).await;
    assert_eq!(
        remove(&cell, &third, first.id()).await,
        StatusCode::NO_CONTENT
    );
    for (path, body) in [
        (ACCOUNTS, first.account_body()),
        (DEVICES, first.device_body()),
    ] {
        let retried = first.register(&cell, path, &body).await;
        assert_eq!(retried.status, StatusCode::CONFLICT);
    }
    assert_eq!(listed(&cell, &third).await, [third.id()]);
}
