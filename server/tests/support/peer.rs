//! Signing as a cell in tests (docs/guidelines/cells.md C5; keys.md K1):
//! the cell signature with its statement digest, written again here, and a
//! peer the test plays with no server behind it.

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Method};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::client::random_bytes;
use super::{TestCell, TestResponse};

/// What a cell's signature states, in the order the server reads it
/// (docs/guidelines/cells.md C5).
const STATED: [&str; 15] = [
    "flare-forwarded-by",
    "flare-authenticated",
    "flare-agent",
    "flare-network",
    "flare-request-id",
    "idempotency-key",
    "authorization",
    "flare-group",
    "flare-pairing-claim",
    "range",
    "prefer",
    "content-type",
    "upload-length",
    "upload-offset",
    "upload-complete",
];

/// `flare-statement-digest` of `headers`, written again here: each stated
/// header as its length in eight bytes and its values, each value its
/// length in eight bytes and its bytes.
pub fn statement_digest(headers: &HeaderMap) -> String {
    let mut stated = Vec::new();
    for name in STATED {
        let mut field = Vec::new();
        for value in headers.get_all(name) {
            field.extend_from_slice(&(value.len() as u64).to_be_bytes());
            field.extend_from_slice(value.as_bytes());
        }
        stated.extend_from_slice(&(field.len() as u64).to_be_bytes());
        stated.extend_from_slice(&field);
    }
    format!("sha-256=:{}:", STANDARD.encode(Sha256::digest(&stated)))
}

/// Who signs as a cell: no `nonce` only for `POST /v1/cells/nonces`.
pub struct CellSigning<'a> {
    pub keyid: &'a str,
    pub nonce: Option<&'a str>,
    pub created: i64,
}

/// Signs a request as a cell does, over what `headers` state too, and adds
/// the signature's headers to them.
pub fn sign_cell(
    key: &SigningKey,
    (method, target_uri): (&Method, &str),
    body: Option<&[u8]>,
    with: &CellSigning<'_>,
    headers: &mut HeaderMap,
) {
    let digest = body.map(|body| format!("sha-256=:{}:", STANDARD.encode(Sha256::digest(body))));
    let statement = statement_digest(headers);
    let covered = match digest {
        Some(_) => r#""@method" "@target-uri" "content-digest" "flare-statement-digest""#,
        None => r#""@method" "@target-uri" "flare-statement-digest""#,
    };
    let nonce = with.nonce.map(|nonce| format!(r#";nonce="{nonce}""#));
    let params = format!(
        r#"({covered});created={};keyid="{}"{};alg="ed25519""#,
        with.created,
        with.keyid,
        nonce.unwrap_or_default()
    );
    let mut lines = vec![
        format!("\"@method\": {method}"),
        format!("\"@target-uri\": {target_uri}"),
    ];
    if let Some(digest) = &digest {
        lines.push(format!("\"content-digest\": {digest}"));
    }
    lines.push(format!("\"flare-statement-digest\": {statement}"));
    lines.push(format!("\"@signature-params\": {params}"));
    let signature = key.sign(lines.join("\n").as_bytes()).to_bytes();
    let value = |text: String| HeaderValue::from_str(&text).unwrap();
    headers.insert("signature-input", value(format!("sig1={params}")));
    headers.insert(
        "signature",
        value(format!("sig1=:{}:", STANDARD.encode(signature))),
    );
    headers.insert("flare-statement-digest", value(statement));
    if let Some(digest) = digest {
        headers.insert("content-digest", value(digest));
    }
}

/// A peer the test signs as, with no server behind it.
pub struct TestPeer {
    pub host: &'static str,
    pub key: SigningKey,
    pub number: u8,
}

impl TestPeer {
    pub fn new(host: &'static str, number: u8) -> TestPeer {
        let key = SigningKey::from_bytes(&random_bytes(32).try_into().unwrap());
        TestPeer { host, key, number }
    }

    /// Its entry in a peers file, with no `url`.
    pub fn entry(&self) -> (&str, [u8; 32], u8, Option<&str>) {
        let public = self.key.verifying_key().to_bytes();
        (self.host, public, self.number, None)
    }

    /// A request to `cell` signed as this peer for `host`, and sent with
    /// that `Host`, over `nonce` at the cell's time. A body is JSON with
    /// its digest.
    pub async fn call(
        &self,
        cell: &TestCell,
        host: &str,
        (method, path): (Method, &str),
        body: Option<&Value>,
        nonce: &str,
    ) -> TestResponse {
        let bytes = body.map(|body| serde_json::to_vec(body).unwrap());
        let with = CellSigning {
            keyid: self.host,
            nonce: Some(nonce),
            created: cell.clock.unix(),
        };
        let target = format!("https://{host}{path}");
        let mut headers = HeaderMap::new();
        headers.insert("host", HeaderValue::from_str(host).unwrap());
        if bytes.is_some() {
            headers.insert("content-type", HeaderValue::from_static("application/json"));
        }
        let signed = (&method, target.as_str());
        sign_cell(&self.key, signed, bytes.as_deref(), &with, &mut headers);
        let mut request = axum::http::Request::builder().method(method).uri(path);
        *request.headers_mut().unwrap() = headers;
        let body = bytes.map_or_else(Body::empty, Body::from);
        cell.send(request.body(body).unwrap()).await
    }

    /// Its PUT of `home` for `identity` to `cell`, over a fresh nonce.
    pub async fn put_home(&self, cell: &TestCell, identity: &str, home: &str) -> TestResponse {
        let nonce = fresh(cell).await;
        let (body, path) = (json!({"home": home}), home_path(identity));
        let put = (Method::PUT, path.as_str());
        self.call(cell, &cell.host, put, Some(&body), &nonce).await
    }

    /// Its GET of the home of `identity` from `cell`, over a fresh nonce.
    pub async fn get_home(&self, cell: &TestCell, identity: &str) -> TestResponse {
        let nonce = fresh(cell).await;
        let path = home_path(identity);
        self.call(cell, &cell.host, (Method::GET, &path), None, &nonce)
            .await
    }
}

/// A nonce `cell` gave, for nobody yet.
pub async fn fresh(cell: &TestCell) -> String {
    super::client::TestClient::generate().nonce(cell).await
}

pub fn home_path(identity: &str) -> String {
    format!("/v1/cells/homes/{identity}")
}
