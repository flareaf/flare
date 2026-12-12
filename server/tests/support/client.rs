//! A device as a test drives it (docs/guidelines/keys.md K1, K2): its keys,
//! its credential envelope, and requests signed the way a client signs them.
//! Nothing here calls `server/src/auth`, so a test checks the server against
//! a second writing of both formats.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ed25519_dalek::{Signer, SigningKey};
use flare_server::address::DeviceId;
use flare_server::store::accounts::{DeviceKind, NewDeviceRow};
use rand::RngCore;
use rand::rngs::OsRng;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{TestCell, TestResponse};

/// An account's identity key and one device's key.
pub struct TestClient {
    pub identity: SigningKey,
    pub device: SigningKey,
    /// The device's id, once the cell has given it one.
    pub device_id: Option<String>,
}

/// Who signs and when: the parameters of one request signature.
pub struct Signing<'a> {
    pub keyid: &'a str,
    pub nonce: &'a str,
    pub created: i64,
}

/// The header values a signed request carries.
pub struct SignedHeaders {
    pub signature_input: String,
    pub signature: String,
    /// Present when the request has a body.
    pub content_digest: Option<String>,
}

impl TestClient {
    pub fn generate() -> TestClient {
        let mut seeds = [[0u8; 32]; 2];
        seeds.iter_mut().for_each(|seed| OsRng.fill_bytes(seed));
        TestClient {
            identity: SigningKey::from_bytes(&seeds[0]),
            device: SigningKey::from_bytes(&seeds[1]),
            device_id: None,
        }
    }

    /// The body of `POST /v1/devices` for this device, with no key
    /// packages.
    pub fn device_body(&self) -> Value {
        json!({"credential": b64url(&self.credential()), "key_packages": []})
    }

    /// The body of `POST /v1/accounts` for this identity and device.
    pub fn account_body(&self) -> Value {
        let identity_key = b64url(self.identity.verifying_key().as_bytes());
        json!({"identity_key": identity_key, "device": self.device_body()})
    }

    /// A new account on `cell`, as the device that made it.
    pub async fn new_account(cell: &TestCell) -> TestClient {
        let mut client = TestClient::generate();
        let response = client
            .register(cell, "/v1/accounts", &client.account_body())
            .await;
        client.joined(&response);
        client
    }

    /// Another device of this client's account, added to `cell`.
    pub async fn add_device(&self, cell: &TestCell) -> TestClient {
        let mut client = TestClient {
            identity: self.identity.clone(),
            ..TestClient::generate()
        };
        let response = client
            .register(cell, "/v1/devices", &client.device_body())
            .await;
        client.joined(&response);
        client
    }

    /// Sends a registration body a test wrote, signed as a device signs its
    /// own registration: by the device key, named by the key.
    pub async fn register(&self, cell: &TestCell, path: &str, body: &Value) -> TestResponse {
        let keyid = self.key_id();
        self.signed_as(cell, &keyid, Method::POST, path, Some(body))
            .await
    }

    /// Takes the id the cell gave this device in a 201.
    fn joined(&mut self, response: &TestResponse) {
        assert_eq!(response.status, StatusCode::CREATED);
        let device_id = response.json()["device_id"].as_str().unwrap().to_owned();
        self.device_id = Some(device_id);
    }

    /// An agent this client's account sponsors, put in the store directly:
    /// over the API only pairing makes one. `not_after` is in unix seconds.
    pub async fn store_agent(&self, cell: &TestCell, not_after: Option<i64>) -> TestClient {
        let agent = TestClient {
            identity: self.identity.clone(),
            ..TestClient::generate()
        };
        let device_id = DeviceId::new(&cell.host).unwrap();
        let ends = not_after.map_or(0, |end| u64::try_from(end).unwrap());
        let row = NewDeviceRow {
            device_id: device_id.clone(),
            identity_key: self.identity.verifying_key().to_bytes(),
            kind: DeviceKind::Agent,
            subject_key: agent.device_key(),
            credential: build_credential(2, &self.identity, &agent.device_key(), ends),
            not_after,
        };
        let now = cell.state.clock.unix();
        let added = cell.state.store.device_add(row, Vec::new(), now).await;
        added.unwrap();
        TestClient {
            device_id: Some(device_id.to_string()),
            ..agent
        }
    }

    /// The id the cell gave this device.
    pub fn id(&self) -> &str {
        self.device_id
            .as_deref()
            .expect("the client has no device yet")
    }

    /// The `keyid` of this device's registration: its public key, because
    /// it has no id yet.
    pub fn key_id(&self) -> String {
        b64url(&self.device_key())
    }

    /// The mailbox the cell made for this device: a number no response
    /// carries, read from the store.
    pub async fn mailbox_id(&self, cell: &TestCell) -> i64 {
        let device_id: DeviceId = self.id().parse().unwrap();
        let row = cell.state.store.device_get(device_id).await.unwrap();
        row.unwrap().mailbox_id
    }

    /// Publishes `n` new key packages for this device and returns their
    /// bytes, oldest first. A cell never reads a key package, so random
    /// bytes stand for one.
    pub async fn publish_key_packages(&self, cell: &TestCell, n: usize) -> Vec<Vec<u8>> {
        let packages: Vec<Vec<u8>> = (0..n).map(|_| random_bytes(64)).collect();
        let texts: Vec<String> = packages.iter().map(|bytes| b64url(bytes)).collect();
        let path = format!("/v1/devices/{}/key-packages", self.id());
        let body = json!({"key_packages": texts});
        let response = self.signed(cell, Method::PUT, &path, Some(body)).await;
        assert_eq!(response.status, StatusCode::OK);
        packages
    }

    /// Registers a contact token that can be spent any number of times and
    /// returns it as an invite carries it: `selector@host/secret`.
    pub async fn invite(&self, cell: &TestCell) -> String {
        self.contact_token(cell, "many").await
    }

    /// The same, for a token its first claim spends.
    pub async fn invite_once(&self, cell: &TestCell) -> String {
        self.contact_token(cell, "once").await
    }

    async fn contact_token(&self, cell: &TestCell, uses: &str) -> String {
        let selector = b64url(&random_bytes(12));
        let secret = b64url(&random_bytes(32));
        let secret_hash = b64url(&Sha256::digest(secret.as_bytes()));
        let body = json!({"selector": selector, "secret_hash": secret_hash, "uses": uses});
        let response = self
            .signed(cell, Method::POST, "/v1/contact-tokens", Some(body))
            .await;
        assert_eq!(response.status, StatusCode::CREATED);
        format!("{selector}@{}/{secret}", cell.host)
    }

    /// The device's public key: the one its requests verify under.
    pub fn device_key(&self) -> [u8; 32] {
        self.device.verifying_key().to_bytes()
    }

    /// The envelope in which the identity key vouches for the device.
    pub fn credential(&self) -> Vec<u8> {
        build_credential(1, &self.identity, &self.device_key(), 0)
    }

    /// A fresh nonce from the cell.
    pub async fn nonce(&self, cell: &TestCell) -> String {
        let request = Request::post("/v1/auth/challenges").body(Body::empty());
        let response = cell.send(request.unwrap()).await;
        assert_eq!(response.status, StatusCode::CREATED);
        response.json()["nonce"].as_str().unwrap().to_owned()
    }

    /// A request to `cell` signed by the device key. A body is sent as JSON
    /// with its digest.
    pub fn request(
        &self,
        cell: &TestCell,
        method: Method,
        path: &str,
        body: Option<&[u8]>,
        with: &Signing<'_>,
    ) -> Request<Body> {
        let target_uri = format!("https://{}{path}", cell.host);
        let signed = sign_request(&self.device, &method, &target_uri, body, with);
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, &cell.host)
            .header("signature-input", signed.signature_input)
            .header("signature", signed.signature);
        if let Some(digest) = signed.content_digest {
            request = request
                .header(header::CONTENT_TYPE, "application/json")
                .header("content-digest", digest);
        }
        let body = body.map_or_else(Body::empty, |bytes| Body::from(bytes.to_vec()));
        request.body(body).unwrap()
    }

    /// Sends a request signed with a fresh nonce, at the cell's time, as the
    /// client's device.
    pub async fn signed(
        &self,
        cell: &TestCell,
        method: Method,
        path: &str,
        json: Option<Value>,
    ) -> TestResponse {
        self.signed_as(cell, self.id(), method, path, json.as_ref())
            .await
    }

    /// Sends a request signed with a fresh nonce, at the cell's time, by the
    /// device key under `keyid`.
    pub async fn signed_as(
        &self,
        cell: &TestCell,
        keyid: &str,
        method: Method,
        path: &str,
        json: Option<&Value>,
    ) -> TestResponse {
        let nonce = self.nonce(cell).await;
        let with = Signing {
            keyid,
            nonce: &nonce,
            created: cell.clock.unix(),
        };
        let body = json.map(|value| serde_json::to_vec(value).unwrap());
        let request = self.request(cell, method, path, body.as_deref(), &with);
        cell.send(request).await
    }
}

/// Base64url without padding: how a JSON body carries bytes.
pub fn b64url(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// `len` bytes from the operating system's random source.
pub fn random_bytes(len: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; len];
    OsRng.fill_bytes(&mut bytes);
    bytes
}

/// An unsigned POST of a JSON body.
pub fn post_json(path: &str, body: &Value) -> Request<Body> {
    let request = Request::post(path).header(header::CONTENT_TYPE, "application/json");
    let bytes = serde_json::to_vec(body).unwrap();
    request.body(Body::from(bytes)).unwrap()
}

/// Signs a request the way the profile says (RFC 9421, Ed25519).
pub fn sign_request(
    key: &SigningKey,
    method: &Method,
    target_uri: &str,
    body: Option<&[u8]>,
    with: &Signing<'_>,
) -> SignedHeaders {
    let content_digest =
        body.map(|body| format!("sha-256=:{}:", STANDARD.encode(Sha256::digest(body))));
    let covered = match body {
        Some(_) => r#"("@method" "@target-uri" "content-digest")"#,
        None => r#"("@method" "@target-uri")"#,
    };
    let params = format!(
        r#"{covered};created={};keyid="{}";nonce="{}";alg="ed25519""#,
        with.created, with.keyid, with.nonce
    );
    let base = signature_base(method, target_uri, content_digest.as_deref(), &params);
    let signature = key.sign(base.as_bytes()).to_bytes();
    SignedHeaders {
        signature_input: format!("sig1={params}"),
        signature: format!("sig1=:{}:", STANDARD.encode(signature)),
        content_digest,
    }
}

/// The bytes a request signature is over: one line per covered component,
/// then the parameters, joined by line feeds.
pub fn signature_base(
    method: &Method,
    target_uri: &str,
    content_digest: Option<&str>,
    params: &str,
) -> String {
    let mut lines = vec![
        format!("\"@method\": {method}"),
        format!("\"@target-uri\": {target_uri}"),
    ];
    if let Some(digest) = content_digest {
        lines.push(format!("\"content-digest\": {digest}"));
    }
    lines.push(format!("\"@signature-params\": {params}"));
    lines.join("\n")
}

/// A 142-byte credential envelope: `identity` vouches for `subject_key`.
/// `kind` is 1 for a device and 2 for an agent; `not_after` is 0 for none.
pub fn build_credential(
    kind: u8,
    identity: &SigningKey,
    subject_key: &[u8; 32],
    not_after: u64,
) -> Vec<u8> {
    let mut envelope = b"FLCR".to_vec();
    envelope.extend_from_slice(&[1, kind]);
    envelope.extend_from_slice(identity.verifying_key().as_bytes());
    envelope.extend_from_slice(subject_key);
    envelope.extend_from_slice(&not_after.to_be_bytes());
    let mut signed = b"flare credential v1\0".to_vec();
    signed.extend_from_slice(&envelope);
    envelope.extend_from_slice(&identity.sign(&signed).to_bytes());
    envelope
}
