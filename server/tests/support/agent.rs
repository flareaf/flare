//! An agent's host and its sponsor as a test drives a pairing
//! (docs/guidelines/agents.md A2, A5): the host opens a pairing with a
//! claim whose hash it gives, signs its details with the agent's own key,
//! and reads its token once, with the claim. No token text is written
//! here: a test takes it from the host's read.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::client::{Signing, TestClient, b64url, build_credential, random_bytes};
use super::{TestCell, TestResponse};

pub const PAIRINGS: &str = "/v1/pairings";

/// The header that carries the host's claim secret.
pub const CLAIM: &str = "flare-pairing-claim";

/// An agent's host: its claim secret and the agent's key, which signs its
/// details. The agent has no id until the pairing is approved.
pub struct TestHost {
    /// Base64url, as `Flare-Pairing-Claim` carries it.
    pub claim: String,
    pub agent: TestClient,
}

/// A paired agent: its id, its token, a client that signs as it, and the
/// key packages its sponsor's decision carried.
pub struct TestAgent {
    pub agent_id: String,
    pub token: String,
    pub client: TestClient,
    pub key_packages: Vec<Vec<u8>>,
}

impl Default for TestHost {
    fn default() -> Self {
        TestHost::new()
    }
}

impl TestHost {
    pub fn new() -> TestHost {
        TestHost {
            claim: b64url(&random_bytes(32)),
            agent: TestClient::generate(),
        }
    }

    /// The body of `POST /v1/pairings`: a random hello and the claim's
    /// hash.
    pub fn open_body(&self) -> Value {
        let secret = base64_decode(&self.claim);
        let claim_hash = b64url(&Sha256::digest(&secret));
        json!({"hello": b64url(&random_bytes(64)), "claim_hash": claim_hash})
    }

    /// Opens a pairing and returns its id and code.
    pub async fn open(&self, cell: &TestCell) -> (String, String) {
        let opened = open_with(cell, &self.open_body(), None).await;
        assert_eq!(opened.status, StatusCode::CREATED);
        let pairing = opened.json();
        let id = pairing["pairing_id"].as_str().unwrap().to_owned();
        (id, pairing["code_selector"].as_str().unwrap().to_owned())
    }

    /// Leaves `sealed` as the details, signed by the agent's key and named
    /// by it, with the claim.
    pub async fn details(&self, cell: &TestCell, id: &str, sealed: &[u8]) -> TestResponse {
        let key = self.agent.device_key();
        let keyid = self.agent.key_id();
        self.details_as(cell, id, sealed, &key, &self.agent, &keyid)
            .await
    }

    /// The same with the body's key, the signer and the `keyid` chosen by
    /// the test.
    pub async fn details_as(
        &self,
        cell: &TestCell,
        id: &str,
        sealed: &[u8],
        agent_key: &[u8],
        signer: &TestClient,
        keyid: &str,
    ) -> TestResponse {
        let nonce = signer.nonce(cell).await;
        let with = Signing {
            keyid,
            nonce: &nonce,
            created: cell.clock.unix(),
        };
        let body = json!({"details": b64url(sealed), "agent_key": b64url(agent_key)});
        let body = serde_json::to_vec(&body).unwrap();
        let path = format!("{PAIRINGS}/{id}/details");
        let mut request = signer.request(cell, Method::PUT, &path, Some(&body), &with);
        let claim = self.claim.parse().unwrap();
        request.headers_mut().insert(CLAIM, claim);
        cell.send(request).await
    }

    /// The pairing as the host reads it, with its claim and no wait.
    pub async fn wait(&self, cell: &TestCell, id: &str) -> TestResponse {
        wait(cell, id, None, Some(&self.claim), None).await
    }
}

fn base64_decode(text: &str) -> Vec<u8> {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(text)
        .unwrap()
}

/// An unsigned open with `body`, from the network `forwarded` names.
pub async fn open_with(cell: &TestCell, body: &Value, forwarded: Option<&str>) -> TestResponse {
    let mut request = Request::post(PAIRINGS)
        .header(header::HOST, &cell.host)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(address) = forwarded {
        request = request.header("x-forwarded-for", address);
    }
    let bytes = serde_json::to_vec(body).unwrap();
    cell.send(request.body(Body::from(bytes)).unwrap()).await
}

/// A read of the pairing: `after` as the query, the claim and `Prefer`
/// when given.
pub async fn wait(
    cell: &TestCell,
    id: &str,
    after: Option<&str>,
    claim: Option<&str>,
    prefer: Option<u64>,
) -> TestResponse {
    let query = after.map_or_else(String::new, |after| format!("?after={after}"));
    let mut request =
        Request::get(format!("{PAIRINGS}/{id}{query}")).header(header::HOST, &cell.host);
    if let Some(claim) = claim {
        request = request.header(CLAIM, claim);
    }
    if let Some(seconds) = prefer {
        request = request.header("prefer", format!("wait={seconds}"));
    }
    cell.send(request.body(Body::empty()).unwrap()).await
}

/// `device` looks the code up.
pub async fn find(cell: &TestCell, device: &TestClient, code: &str) -> TestResponse {
    let path = format!("{PAIRINGS}/codes/{code}");
    device.signed(cell, Method::GET, &path, None).await
}

/// `device` leaves an answer of `len` random bytes.
pub async fn answer_bytes(
    cell: &TestCell,
    device: &TestClient,
    id: &str,
    len: usize,
) -> StatusCode {
    let path = format!("{PAIRINGS}/{id}/answer");
    let body = json!({"answer": b64url(&random_bytes(len))});
    device
        .signed(cell, Method::PUT, &path, Some(body))
        .await
        .status
}

/// `device` leaves a 64-byte answer.
pub async fn answer(cell: &TestCell, device: &TestClient, id: &str) -> StatusCode {
    answer_bytes(cell, device, id, 64).await
}

/// `device` sends a decision.
pub async fn decide(cell: &TestCell, device: &TestClient, id: &str, body: Value) -> TestResponse {
    let path = format!("{PAIRINGS}/{id}/decision");
    device.signed(cell, Method::PUT, &path, Some(body)).await
}

/// RFC 3339 of unix seconds.
pub fn rfc3339(unix: i64) -> String {
    OffsetDateTime::from_unix_timestamp(unix)
        .unwrap()
        .format(&Rfc3339)
        .unwrap()
}

/// The `credential` of a decision or a renewal: an envelope of `kind`
/// signed by `signer` for `agent_key`, ending at `not_after`, with
/// `expires_at` stated as given and `packages` as its key packages.
pub fn credential_with(
    kind: u8,
    signer: &TestClient,
    agent_key: &[u8; 32],
    not_after: i64,
    expires_at: &str,
    packages: &[Vec<u8>],
) -> Value {
    let envelope = build_credential(
        kind,
        &signer.identity,
        agent_key,
        u64::try_from(not_after).unwrap(),
    );
    let texts: Vec<String> = packages.iter().map(|bytes| b64url(bytes)).collect();
    json!({"credential": b64url(&envelope), "expires_at": expires_at, "key_packages": texts})
}

/// An agent's credential by `sponsor` for `agent_key`, `days` ahead.
pub fn credential(
    sponsor: &TestClient,
    agent_key: &[u8; 32],
    days: i64,
    cell: &TestCell,
    packages: &[Vec<u8>],
) -> Value {
    let not_after = cell.clock.unix() + days * 86_400;
    credential_with(
        2,
        sponsor,
        agent_key,
        not_after,
        &rfc3339(not_after),
        packages,
    )
}

/// An approval with a random reply and `credential`.
pub fn approve(credential: Value) -> Value {
    json!({"approve": true, "reply": b64url(&random_bytes(64)), "credential": credential})
}

/// Two random key packages.
pub fn packages() -> Vec<Vec<u8>> {
    (0..2).map(|_| random_bytes(64)).collect()
}

/// A pairing opened by a new host and answered by `sponsor`, the host's
/// details left: ready for a decision.
pub async fn detailed(cell: &TestCell, sponsor: &TestClient) -> (TestHost, String) {
    let host = TestHost::new();
    let (id, code) = host.open(cell).await;
    assert_eq!(find(cell, sponsor, &code).await.status, StatusCode::OK);
    assert_eq!(answer(cell, sponsor, &id).await, StatusCode::NO_CONTENT);
    let left = host.details(cell, &id, &random_bytes(64)).await;
    assert_eq!(left.status, StatusCode::NO_CONTENT);
    (host, id)
}

/// Runs all four legs for an agent of `sponsor`'s account whose credential
/// ends `days` ahead, and reads the token as the host does.
pub async fn pair_agent(cell: &TestCell, sponsor: &TestClient, days: i64) -> TestAgent {
    let (host, id) = detailed(cell, sponsor).await;
    let key_packages = packages();
    let agent_key = host.agent.device_key();
    let body = approve(credential(sponsor, &agent_key, days, cell, &key_packages));
    let decided = decide(cell, sponsor, &id, body).await;
    assert_eq!(decided.status, StatusCode::OK);
    let read = host.wait(cell, &id).await;
    assert_eq!(read.status, StatusCode::OK);
    let pairing = read.json();
    assert_eq!(pairing["state"], "approved");
    let agent_id = pairing["agent_id"].as_str().unwrap().to_owned();
    let token = pairing["delivery_token"].as_str().unwrap().to_owned();
    let client = TestClient {
        identity: sponsor.identity.clone(),
        device: host.agent.device.clone(),
        device_id: Some(agent_id.clone()),
    };
    TestAgent {
        agent_id,
        token,
        client,
        key_packages,
    }
}
