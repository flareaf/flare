//! Registration on a cell (docs/guidelines/keys.md K1, K2): an account or a
//! device is registered only by a request the device key in its credential
//! signed, and a signature counts only for the cell it names.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use flare_server::address::DeviceId;
use serde_json::{Value, json};
use support::client::{Signing, TestClient, b64url, build_credential, post_json};
use support::{TestCell, TestResponse};

const ACCOUNTS: &str = "/v1/accounts";
const DEVICES: &str = "/v1/devices";

/// How many devices `client`'s account lists.
async fn listed(cell: &TestCell, client: &TestClient) -> usize {
    let response = client.signed(cell, Method::GET, DEVICES, None).await;
    assert_eq!(response.status, StatusCode::OK);
    response.json().as_array().unwrap().len()
}

/// What a 401 says was wrong.
fn refused(response: &TestResponse) -> String {
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    response.json()["detail"].as_str().unwrap().to_owned()
}

/// Registers `client` with `body` and gives it the id it is answered.
async fn join(cell: &TestCell, client: &mut TestClient, path: &str, body: &Value) {
    let response = client.register(cell, path, body).await;
    assert_eq!(response.status, StatusCode::CREATED);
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

/// A registration of `by` at `path`, built with a nonce and a `keyid` the
/// test chose, for the cell `named`.
fn built(by: &TestClient, named: &TestCell, path: &str, keyid: &str, nonce: &str) -> Request<Body> {
    let with = Signing {
        keyid,
        nonce,
        created: named.clock.unix(),
    };
    let body = match path {
        ACCOUNTS => by.account_body(),
        _ => by.device_body(),
    };
    let body = serde_json::to_vec(&body).unwrap();
    by.request(named, Method::POST, path, Some(&body), &with)
}

#[tokio::test]
async fn an_unsigned_registration_is_401_and_stores_nothing() {
    let cell = TestCell::start().await;
    let mut first = TestClient::generate();
    let body = first.account_body();
    let unsigned = cell.send(post_json(ACCOUNTS, &body)).await;
    assert_eq!(refused(&unsigned), "signature");
    // Nothing was stored: the same body, signed, makes the account.
    join(&cell, &mut first, ACCOUNTS, &body).await;

    let mut second = sibling(&first);
    let body = second.device_body();
    let unsigned = cell.send(post_json(DEVICES, &body)).await;
    assert_eq!(refused(&unsigned), "signature");
    assert_eq!(listed(&cell, &first).await, 1);
    join(&cell, &mut second, DEVICES, &body).await;
}

#[tokio::test]
async fn a_registration_signed_by_another_key_is_401() {
    let cell = TestCell::start().await;
    let (mut client, other) = (TestClient::generate(), TestClient::generate());
    // The `keyid` is the credential's key; another key made the signature.
    let body = client.account_body();
    let keyid = client.key_id();
    let forged = other
        .signed_as(&cell, &keyid, Method::POST, ACCOUNTS, Some(&body))
        .await;
    assert_eq!(refused(&forged), "signature");
    join(&cell, &mut client, ACCOUNTS, &body).await;

    let mut second = sibling(&client);
    let body = second.device_body();
    let keyid = second.key_id();
    let forged = other
        .signed_as(&cell, &keyid, Method::POST, DEVICES, Some(&body))
        .await;
    assert_eq!(refused(&forged), "signature");
    join(&cell, &mut second, DEVICES, &body).await;
}

#[tokio::test]
async fn a_keyid_that_is_not_the_credentials_key_is_401() {
    let cell = TestCell::start().await;
    let (client, other) = (TestClient::generate(), TestClient::generate());
    let body = client.account_body();
    // Its own key signs each time: what is wrong is only the name.
    let device_id = DeviceId::new("cell.test").unwrap().to_string();
    let padded = format!("{}=", client.key_id());
    for keyid in [other.key_id(), device_id, padded] {
        let response = client
            .signed_as(&cell, &keyid, Method::POST, ACCOUNTS, Some(&body))
            .await;
        assert_eq!(refused(&response), "signature", "{keyid}");
    }
    let response = client.register(&cell, ACCOUNTS, &body).await;
    assert_eq!(response.status, StatusCode::CREATED);
}

#[tokio::test]
async fn a_copied_credential_cannot_be_registered_by_another() {
    let cell = TestCell::start().await;
    // A credential is public: a device list returns it and every MLS leaf
    // carries it. Whoever registered it first chose the device's key
    // packages and left its owner a 409.
    let mut owner = TestClient::generate();
    let mut second = sibling(&owner);
    let stranger = TestClient::generate();
    let (account, device) = (owner.account_body(), second.device_body());
    let taken = stranger.register(&cell, ACCOUNTS, &account).await;
    assert_eq!(refused(&taken), "signature");
    let taken = stranger.register(&cell, DEVICES, &device).await;
    assert_eq!(refused(&taken), "signature");

    join(&cell, &mut owner, ACCOUNTS, &account).await;
    join(&cell, &mut second, DEVICES, &device).await;
    assert_eq!(listed(&cell, &owner).await, 2);
}

#[tokio::test]
async fn only_the_key_holder_learns_what_is_registered() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let stranger = TestClient::generate();
    let bodies = [
        (ACCOUNTS, client.account_body()),
        (DEVICES, client.device_body()),
    ];
    for (path, body) in bodies {
        // Not the 409 that says the key is registered, and not the 200
        // that carries the device id.
        let asked = stranger.register(&cell, path, &body).await;
        assert_eq!(refused(&asked), "signature");
        let again = client.register(&cell, path, &body).await;
        assert_eq!(again.status, StatusCode::OK);
        assert_eq!(again.json()["device_id"], client.id());
    }
    // A body that is wrong in itself is refused before the signature is
    // looked at: that says nothing the cell has stored.
    let agent = build_credential(2, &client.identity, &client.device_key(), 0);
    let mut body = client.account_body();
    body["device"]["credential"] = json!(b64url(&agent));
    let asked = stranger.register(&cell, ACCOUNTS, &body).await;
    assert_eq!(asked.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn a_nonce_another_key_signed_with_is_401() {
    let cell = TestCell::start().await;
    let known = TestClient::new_account(&cell).await;
    let nonce = known.nonce(&cell).await;
    let with = Signing {
        keyid: known.id(),
        nonce: &nonce,
        created: cell.clock.unix(),
    };
    let request = known.request(&cell, Method::GET, DEVICES, None, &with);
    assert_eq!(cell.send(request).await.status, StatusCode::OK);
    // The nonce signed one request: a registration cannot sign with it.
    let new = TestClient::generate();
    let request = built(&new, &cell, ACCOUNTS, &new.key_id(), &nonce);
    assert_eq!(refused(&cell.send(request).await), "signature");
    let response = new.register(&cell, ACCOUNTS, &new.account_body()).await;
    assert_eq!(response.status, StatusCode::CREATED);

    // And the nonce a device registered with is spent: its next request
    // needs another.
    let mut third = TestClient::generate();
    let nonce = third.nonce(&cell).await;
    let request = built(&third, &cell, ACCOUNTS, &third.key_id(), &nonce);
    let response = cell.send(request).await;
    assert_eq!(response.status, StatusCode::CREATED);
    third.device_id = Some(response.json()["device_id"].as_str().unwrap().to_owned());
    let with = Signing {
        keyid: third.id(),
        nonce: &nonce,
        created: cell.clock.unix(),
    };
    let request = third.request(&cell, Method::GET, DEVICES, None, &with);
    assert_eq!(refused(&cell.send(request).await), "signature");
    assert_eq!(listed(&cell, &third).await, 1);
}

#[tokio::test]
async fn a_request_signed_for_another_host_is_401() {
    let cell = TestCell::start().await;
    // Only builds requests: they name `other.test` in `Host` and in what
    // is signed, and are sent to `cell`.
    let other = TestCell::start_as("other.test").await;
    let client = TestClient::new_account(&cell).await;
    let nonce = client.nonce(&cell).await;
    let with = Signing {
        keyid: client.id(),
        nonce: &nonce,
        created: cell.clock.unix(),
    };
    // The signature is good for the name it carries, and that is not this
    // cell's.
    let request = client.request(&other, Method::GET, DEVICES, None, &with);
    assert_eq!(refused(&cell.send(request).await), "signature");
    assert_eq!(listed(&cell, &client).await, 1);

    let new = TestClient::generate();
    let nonce = new.nonce(&cell).await;
    let request = built(&new, &other, ACCOUNTS, &new.key_id(), &nonce);
    assert_eq!(refused(&cell.send(request).await), "signature");
    let response = new.register(&cell, ACCOUNTS, &new.account_body()).await;
    assert_eq!(response.status, StatusCode::CREATED);
}

#[tokio::test]
async fn the_host_is_compared_without_case() {
    // The cell's own host is `cell.test`; `Cell.Test` is what the client
    // writes in `Host` and signs.
    let cell = TestCell::start_as("Cell.Test").await;
    assert_eq!(cell.state.config.cell_host, "cell.test");
    let client = TestClient::new_account(&cell).await;
    assert!(client.id().ends_with("@cell.test"));
    assert_eq!(listed(&cell, &client).await, 1);
}

#[tokio::test]
async fn a_body_changed_after_signing_is_401() {
    let cell = TestCell::start().await;
    let (client, other) = (TestClient::generate(), TestClient::generate());
    let (keyid, nonce) = (client.key_id(), client.nonce(&cell).await);
    let signed = built(&client, &cell, ACCOUNTS, &keyid, &nonce);
    let (parts, _) = signed.into_parts();
    let swapped = serde_json::to_vec(&other.account_body()).unwrap();
    let request = Request::from_parts(parts, Body::from(swapped));
    assert_eq!(refused(&cell.send(request).await), "digest");
    // The body it was signed with registers, with the same nonce: the
    // refusal bound it to nobody.
    let signed = built(&client, &cell, ACCOUNTS, &keyid, &nonce);
    assert_eq!(cell.send(signed).await.status, StatusCode::CREATED);
}

#[tokio::test]
async fn a_registration_without_a_digest_registers_nothing() {
    let cell = TestCell::start().await;
    let client = TestClient::generate();
    let keyid = client.key_id();
    let body = serde_json::to_vec(&client.account_body()).unwrap();
    // Signed as a request with no body, then sent with the account's.
    let mut smuggled = Vec::new();
    for announced in [false, true] {
        let nonce = client.nonce(&cell).await;
        let with = Signing {
            keyid: &keyid,
            nonce: &nonce,
            created: cell.clock.unix(),
        };
        let signed = client.request(&cell, Method::POST, ACCOUNTS, None, &with);
        let (mut parts, _) = signed.into_parts();
        let json = header::HeaderValue::from_static("application/json");
        parts.headers.insert(header::CONTENT_TYPE, json);
        if announced {
            parts
                .headers
                .insert(header::CONTENT_LENGTH, body.len().into());
        }
        let request = Request::from_parts(parts, Body::from(body.clone()));
        smuggled.push(cell.send(request).await);
    }
    // No header says there is a body: the handler is given an empty one.
    assert_eq!(smuggled[0].status, StatusCode::BAD_REQUEST);
    // A length says there is one, and no digest covers it.
    assert_eq!(refused(&smuggled[1]), "signature");
    let response = client
        .register(&cell, ACCOUNTS, &client.account_body())
        .await;
    assert_eq!(response.status, StatusCode::CREATED);
}
