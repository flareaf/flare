//! Accounts and devices on a cell (docs/guidelines/keys.md K1, K2;
//! ARCHITECTURE.md D3, D5): what a credential must be to make an account or
//! add a device, who lists and removes devices, and whose signature the
//! `Device` extractor accepts.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use flare_server::address::DeviceId;
use serde_json::{Value, json};
use support::client::{TestClient, b64url, build_credential};
use support::{START, TestCell};

const ACCOUNTS: &str = "/v1/accounts";
const DEVICES: &str = "/v1/devices";

/// The status a registration of `body` gets, signed by `by`'s device key.
async fn post(cell: &TestCell, by: &TestClient, path: &str, body: &Value) -> StatusCode {
    by.register(cell, path, body).await.status
}

/// The device ids `client`'s account lists, or the status that refused it.
async fn list(cell: &TestCell, client: &TestClient) -> Result<Vec<String>, StatusCode> {
    let response = client.signed(cell, Method::GET, DEVICES, None).await;
    if response.status != StatusCode::OK {
        return Err(response.status);
    }
    let devices = response.json();
    let ids = devices.as_array().unwrap().iter();
    Ok(ids
        .map(|device| device["device_id"].as_str().unwrap().to_owned())
        .collect())
}

/// What `by` is told when it removes the device with `device_id`.
async fn remove(cell: &TestCell, by: &TestClient, device_id: &str) -> StatusCode {
    let path = format!("{DEVICES}/{device_id}");
    by.signed(cell, Method::DELETE, &path, None).await.status
}

fn ids(clients: &[&TestClient]) -> Vec<String> {
    clients
        .iter()
        .map(|client| client.id().to_owned())
        .collect()
}

#[tokio::test]
async fn create_account_returns_the_device() {
    let cell = TestCell::start().await;
    let client = TestClient::generate();
    let response = client
        .register(&cell, ACCOUNTS, &client.account_body())
        .await;
    assert_eq!(response.status, StatusCode::CREATED);
    let device = response.json();
    let device_id = device["device_id"].as_str().unwrap();
    assert!(device_id.ends_with("@cell.test"));
    assert!(device_id.parse::<DeviceId>().is_ok());
    assert_eq!(device["credential"], b64url(&client.credential()));
    assert_eq!(device["last_seen_at"], Value::Null);
}

#[tokio::test]
async fn create_twice_answers_the_same_device() {
    let cell = TestCell::start().await;
    let client = TestClient::generate();
    let body = client.account_body();
    let first = client.register(&cell, ACCOUNTS, &body).await;
    assert_eq!(first.status, StatusCode::CREATED);
    let again = client.register(&cell, ACCOUNTS, &body).await;
    assert_eq!(again.status, StatusCode::OK);
    assert_eq!(again.json()["device_id"], first.json()["device_id"]);

    // A device key that is registered cannot open a second account.
    let other = TestClient {
        device: client.device.clone(),
        ..TestClient::generate()
    };
    let second = other.register(&cell, ACCOUNTS, &other.account_body()).await;
    assert_eq!(second.status, StatusCode::CONFLICT);
    assert_eq!(second.json()["status"], 409);
}

#[tokio::test]
async fn credential_signed_by_another_key_is_422() {
    let cell = TestCell::start().await;
    let client = TestClient::generate();
    let other = TestClient::generate();
    // The envelope names the client's identity key; another key signed it.
    let mut envelope = build_credential(1, &other.identity, &client.device_key(), 0);
    envelope[6..38].copy_from_slice(client.identity.verifying_key().as_bytes());
    let mut body = client.account_body();
    body["device"]["credential"] = json!(b64url(&envelope));
    let response = client.register(&cell, ACCOUNTS, &body).await;
    assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(response.json()["detail"], "credential");
}

#[tokio::test]
async fn identity_key_that_differs_from_the_credential_is_422() {
    let cell = TestCell::start().await;
    let client = TestClient::generate();
    let other = TestClient::generate();
    let mut body = client.account_body();
    body["identity_key"] = json!(b64url(other.identity.verifying_key().as_bytes()));
    assert_eq!(
        post(&cell, &client, ACCOUNTS, &body).await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[tokio::test]
async fn agent_credential_is_422_for_an_account() {
    let cell = TestCell::start().await;
    let client = TestClient::generate();
    let envelope = build_credential(2, &client.identity, &client.device_key(), 0);
    let mut body = client.account_body();
    body["device"]["credential"] = json!(b64url(&envelope));
    assert_eq!(
        post(&cell, &client, ACCOUNTS, &body).await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[tokio::test]
async fn expired_credential_is_422() {
    let cell = TestCell::start().await;
    let client = TestClient::generate();
    let now = u64::try_from(START).unwrap();
    let ending = |not_after: u64| {
        let envelope = build_credential(1, &client.identity, &client.device_key(), not_after);
        let mut body = client.account_body();
        body["device"]["credential"] = json!(b64url(&envelope));
        body
    };
    // A credential ends at its `not_after`, not after it.
    assert_eq!(
        post(&cell, &client, ACCOUNTS, &ending(now)).await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        post(&cell, &client, ACCOUNTS, &ending(now + 1)).await,
        StatusCode::CREATED
    );
}

#[tokio::test]
async fn malformed_key_package_is_422() {
    let cell = TestCell::start().await;
    let client = TestClient::generate();
    for packages in [json!(["not base64url!"]), json!([""])] {
        let mut body = client.account_body();
        body["device"]["key_packages"] = packages;
        let response = client.register(&cell, ACCOUNTS, &body).await;
        assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(response.json()["detail"], "key package");
    }
}

#[tokio::test]
async fn list_shows_only_live_devices_of_the_account() {
    let cell = TestCell::start().await;
    let first = TestClient::new_account(&cell).await;
    let second = first.add_device(&cell).await;
    let stranger = TestClient::new_account(&cell).await;
    assert_eq!(list(&cell, &first).await, Ok(ids(&[&first, &second])));
    assert_eq!(list(&cell, &stranger).await, Ok(ids(&[&stranger])));

    assert_eq!(
        remove(&cell, &first, second.id()).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(list(&cell, &first).await, Ok(ids(&[&first])));
}

#[tokio::test]
async fn add_device_then_both_can_sign() {
    let cell = TestCell::start().await;
    let first = TestClient::new_account(&cell).await;
    let second = first.add_device(&cell).await;
    assert_ne!(first.id(), second.id());
    let both = ids(&[&first, &second]);
    assert_eq!(list(&cell, &first).await, Ok(both.clone()));
    assert_eq!(list(&cell, &second).await, Ok(both));
}

#[tokio::test]
async fn add_device_for_an_unknown_identity_is_422() {
    let cell = TestCell::start().await;
    let client = TestClient::generate();
    // Signed by the key the credential names: only its holder is told that
    // the cell does not know the identity key.
    let response = client.register(&cell, DEVICES, &client.device_body()).await;
    assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(response.json()["detail"], "credential");
}

#[tokio::test]
async fn add_the_same_device_twice_answers_it() {
    let cell = TestCell::start().await;
    let first = TestClient::new_account(&cell).await;
    let second = first.add_device(&cell).await;
    for known in [&first, &second] {
        let again = known.register(&cell, DEVICES, &known.device_body()).await;
        assert_eq!(again.status, StatusCode::OK);
        assert_eq!(again.json()["device_id"], known.id());
    }
    assert_eq!(list(&cell, &first).await, Ok(ids(&[&first, &second])));
}

#[tokio::test]
async fn removed_device_signature_is_401() {
    let cell = TestCell::start().await;
    let first = TestClient::new_account(&cell).await;
    let second = first.add_device(&cell).await;
    assert_eq!(
        remove(&cell, &first, second.id()).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(list(&cell, &second).await, Err(StatusCode::UNAUTHORIZED));
    // Removed twice is not found, and the key does not come back as a new
    // device.
    assert_eq!(
        remove(&cell, &first, second.id()).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        post(&cell, &second, DEVICES, &second.device_body()).await,
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn a_device_can_remove_itself() {
    let cell = TestCell::start().await;
    let first = TestClient::new_account(&cell).await;
    let second = first.add_device(&cell).await;
    assert_eq!(
        remove(&cell, &second, second.id()).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(list(&cell, &second).await, Err(StatusCode::UNAUTHORIZED));
    assert_eq!(list(&cell, &first).await, Ok(ids(&[&first])));
}

#[tokio::test]
async fn cannot_remove_a_device_of_another_account() {
    let cell = TestCell::start().await;
    let mine = TestClient::new_account(&cell).await;
    let theirs = TestClient::new_account(&cell).await;
    // The same answer as for an id nobody has, an id of another cell and a
    // text that is no id: the caller learns nothing about any of them.
    let nobody = DeviceId::new("cell.test").unwrap().to_string();
    let elsewhere = mine.id().replace("@cell.test", "@other.test");
    let refused = [theirs.id(), nobody.as_str(), elsewhere.as_str(), "laptop"];
    for device_id in refused {
        let status = remove(&cell, &mine, device_id).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    assert_eq!(list(&cell, &theirs).await, Ok(ids(&[&theirs])));
    assert_eq!(list(&cell, &mine).await, Ok(ids(&[&mine])));
}

#[tokio::test]
async fn unknown_keyid_is_401() {
    let cell = TestCell::start().await;
    let mut client = TestClient::generate();
    let nobody = DeviceId::new("cell.test").unwrap().to_string();
    for keyid in [nobody.as_str(), "device@cell.test", "device"] {
        client.device_id = Some(keyid.to_owned());
        assert_eq!(list(&cell, &client).await, Err(StatusCode::UNAUTHORIZED));
    }
}

#[tokio::test]
async fn keyid_of_another_cell_is_401() {
    let cell = TestCell::start().await;
    let mut client = TestClient::new_account(&cell).await;
    assert!(list(&cell, &client).await.is_ok());
    client.device_id = Some(client.id().replace("@cell.test", "@other.test"));
    assert_eq!(list(&cell, &client).await, Err(StatusCode::UNAUTHORIZED));
}

#[tokio::test]
async fn unsigned_request_is_401() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let request = Request::get(DEVICES).body(Body::empty()).unwrap();
    let response = cell.send(request).await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    assert_eq!(response.json()["detail"], "signature");

    let path = format!("{DEVICES}/{}", client.id());
    let request = Request::delete(path).body(Body::empty()).unwrap();
    assert_eq!(cell.send(request).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(list(&cell, &client).await, Ok(ids(&[&client])));
}

#[tokio::test]
async fn an_agent_signature_cannot_manage_devices() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let agent = sponsor.store_agent(&cell, None).await;
    assert_eq!(list(&cell, &agent).await, Err(StatusCode::FORBIDDEN));
    assert_eq!(
        remove(&cell, &agent, sponsor.id()).await,
        StatusCode::FORBIDDEN
    );
    // An agent is not a device: the list leaves it out, and it is not
    // removed as one.
    assert_eq!(list(&cell, &sponsor).await, Ok(ids(&[&sponsor])));
    assert_eq!(
        remove(&cell, &sponsor, agent.id()).await,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn an_expired_agent_signature_is_401() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let agent = sponsor.store_agent(&cell, Some(START + 100)).await;
    // Until its credential ends the agent is who signed, and is told so.
    cell.advance(99);
    assert_eq!(list(&cell, &agent).await, Err(StatusCode::FORBIDDEN));
    cell.advance(1);
    assert_eq!(list(&cell, &agent).await, Err(StatusCode::UNAUTHORIZED));
}

#[tokio::test]
async fn the_device_has_a_mailbox() {
    let cell = TestCell::start().await;
    let first = TestClient::new_account(&cell).await;
    let second = first.add_device(&cell).await;
    let (one, two) = (
        first.mailbox_id(&cell).await,
        second.mailbox_id(&cell).await,
    );
    assert!(one > 0 && two > 0);
    assert_ne!(one, two);
}
