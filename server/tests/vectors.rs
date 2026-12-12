//! The wire formats against `contracts/` (docs/guidelines/keys.md K1, K2,
//! K3; docs/threesix-lineage.md "Kept as is"): the cases the core crate and
//! the app test against too. They are made here from fixed test keys. With
//! `FLARE_WRITE_VECTORS=1`, `vectors_are_current` writes the files; without
//! it they must hold what this file makes.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::path::PathBuf;

use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::SigningKey;
use flare_server::auth::credential::{self, CredentialError, CredentialKind};
use flare_server::auth::signature::{self, SignatureError};
use flare_server::auth::tokens::{b64, sha256, unb64};
use flare_server::service::keys::key_package_ref;
use serde_json::{Value, json};
use support::client::{Signing, TestClient, build_credential, sign_request};
use support::{START, TestCell};

const SIGNATURE_FORMAT: &str = "Request signatures (docs/guidelines/keys.md K1): RFC 9421 with Ed25519, in one shape. \
Signature-Input is sig1=(\"@method\" \"@target-uri\" \"content-digest\");created=<unix seconds>;keyid=\"<id>\";nonce=\"<nonce>\";alg=\"ed25519\", \
and the list is (\"@method\" \"@target-uri\") when the request has no body. Signature is sig1=:<base64>: and Content-Digest is \
sha-256=:<base64>:, both in standard base64 with padding. The signed bytes are one line per covered component, such as \
\"@method\": POST, then \"@signature-params\": followed by everything after sig1= in Signature-Input; the lines are joined by a \
line feed and none follows the last. created may differ from the verifier's clock by 60 seconds. @target-uri is https://, the \
host of the cell the request is sent to, then the path and query; a cell refuses a signature that names another host. A device \
that registers (POST /v1/accounts, POST /v1/devices) has no id yet: it signs with the device key in its credential and keyid is \
that public key in base64url without padding. In a case, public_key is the key the request is verified under, now is the \
verifier's clock in unix seconds, and expect is ok or the reason for refusal; public_key and body are base64url without padding. \
The keys are test keys: Ed25519 seeds of 32 bytes of 0x08 (the device) and 0x09 (another key).";

const CREDENTIAL_FORMAT: &str = "Credential envelopes (docs/guidelines/keys.md K2): 142 bytes. \"FLCR\" (4), version 1 (1), kind 1 for a \
device or 2 for an agent (1), identity key (32), subject key (32), not-after as unix seconds in a big-endian u64 with 0 for \
none (8), then an Ed25519 signature (64) by the identity key over the 20 bytes \"flare credential v1\" and a zero byte, followed \
by the first 78 bytes of the envelope. In a case, envelope and the keys are base64url without padding; expect is ok, with \
what the envelope says in credential, or the reason for refusal. The keys are test keys: Ed25519 seeds of 32 bytes of 0x07 \
(the identity), 0x08 (the device), 0x09 (another key).";

const KEY_PACKAGE_REF_FORMAT: &str = "Key package references (docs/guidelines/keys.md K3; docs/guidelines/cells.md C1): how a welcome names the key \
package it was made for. The reference is the SHA-256 of the key package's bytes in base64url without padding, then @ and the \
host of the cell that holds the package. In a case, key_package is base64url without padding. The bytes are not MLS key \
packages: a cell never reads one.";

const CONTACT_TOKEN_FORMAT: &str = "Contact tokens (docs/guidelines/keys.md K3, K4): a token is <selector>@<host>/<secret>, sent as Authorization: Bearer \
<token>. The selector is 1 to 64 of A-Z a-z 0-9 _ and -, the host is the cell the token was registered on, and the secret is \
everything after the first slash. At registration the cell is given secret_hash: the SHA-256, in base64url without padding, of \
the secret's bytes exactly as they stand in the token. In a case, a cell with the host cell.test has selector registered with \
secret_hash, and expect is ok when token then claims key packages, or refused when it is answered 401.";

const KEYID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaa@cell.test";
const BODY: &[u8] = br#"{"hello":"flare"}"#;

fn key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

struct Case<'a> {
    name: &'a str,
    signer: u8,
    method: Method,
    body: Option<&'a [u8]>,
    now: i64,
    expect: &'a str,
    keyid: &'a str,
}

/// One request to `/v1/devices`, signed at `START` and checked at `now`
/// under the device's key.
fn signature_case(case: Case<'_>) -> Value {
    let nonce = b64(&[0x0a; 32]);
    let with = Signing {
        keyid: case.keyid,
        nonce: &nonce,
        created: START,
    };
    let target_uri = "https://cell.test/v1/devices";
    let signed = sign_request(
        &key(case.signer),
        &case.method,
        target_uri,
        case.body,
        &with,
    );
    let mut headers = json!({
        "signature-input": signed.signature_input,
        "signature": signed.signature,
    });
    if let Some(digest) = signed.content_digest {
        headers["content-digest"] = json!(digest);
    }
    json!({
        "name": case.name,
        "public_key": b64(key(8).verifying_key().as_bytes()),
        "method": case.method.as_str(),
        "target_uri": target_uri,
        "headers": headers,
        "body": b64(case.body.unwrap_or_default()),
        "now": case.now,
        "expect": case.expect,
    })
}

fn signature_vectors() -> Value {
    let case = |name, signer, method, body, now, expect| {
        signature_case(Case {
            name,
            signer,
            method,
            body,
            now,
            expect,
            keyid: KEYID,
        })
    };
    // A registration names the key itself: the device has no id yet.
    let device_key = b64(key(8).verifying_key().as_bytes());
    let registration = Case {
        name: "registration_keyid_is_the_device_key",
        signer: 8,
        method: Method::POST,
        body: Some(BODY),
        now: START,
        expect: "ok",
        keyid: &device_key,
    };
    json!({
        "format": SIGNATURE_FORMAT,
        "cases": [
            case("get_without_body", 8, Method::GET, None, START, "ok"),
            case("post_with_body", 8, Method::POST, Some(BODY), START + 60, "ok"),
            case("invalid_signed_by_another_key", 9, Method::GET, None, START, "invalid"),
            case("stale_created", 8, Method::GET, None, START + 61, "stale"),
            signature_case(registration),
        ],
    })
}

fn credential_vectors() -> Value {
    let identity = key(7);
    let identity_key = b64(identity.verifying_key().as_bytes());
    let subject = key(8).verifying_key().to_bytes();
    let ok = |name: &str, kind: u8, not_after: u64| {
        json!({
            "name": name,
            "envelope": b64(&build_credential(kind, &identity, &subject, not_after)),
            "expect": "ok",
            "credential": {
                "kind": if kind == 1 { "device" } else { "agent" },
                "identity_key": identity_key,
                "subject_key": b64(&subject),
                "not_after": (not_after != 0).then_some(not_after),
            },
        })
    };
    // Signed by another key than the identity key the envelope names.
    let mut forged = build_credential(1, &key(9), &subject, 0);
    forged[6..38].copy_from_slice(identity.verifying_key().as_bytes());
    let thirty_days = 30 * 86_400;
    json!({
        "format": CREDENTIAL_FORMAT,
        "cases": [
            ok("device", 1, 0),
            ok("agent_with_expiry", 2, START.unsigned_abs() + thirty_days),
            {"name": "invalid_signed_by_another_key", "envelope": b64(&forged), "expect": "signature"},
        ],
    })
}

fn key_package_ref_vectors() -> Value {
    let every_byte: Vec<u8> = (0..=255).collect();
    let case = |name: &str, bytes: &[u8], host: &str| {
        json!({
            "name": name,
            "key_package": b64(bytes),
            "host": host,
            "ref": key_package_ref(bytes, host).unwrap(),
        })
    };
    json!({
        "format": KEY_PACKAGE_REF_FORMAT,
        "cases": [
            case("short", b"key package", "cell.test"),
            case("every_byte", &every_byte, "cell.test"),
            case("another_cell", b"key package", "eu1.flare.test"),
        ],
    })
}

fn contact_token_vectors() -> Value {
    let hash = |hashed: &[u8]| b64(&sha256(hashed));
    let case = |name: &str, selector: &str, token: &str, secret_hash: String, expect: &str| json!({"name": name, "selector": selector, "token": token, "secret_hash": secret_hash, "expect": expect});
    // A secret as a client makes one: 32 bytes in base64url.
    let bytes = [5u8; 32];
    let secret = b64(&bytes);
    let whole = |selector: &str| format!("{selector}@cell.test/{secret}");
    json!({
        "format": CONTACT_TOKEN_FORMAT,
        "cases": [
            case("ok", "invite", &whole("invite"), hash(secret.as_bytes()), "ok"),
            case("secret_with_a_slash", "slashed", "slashed@cell.test/a/b", hash(b"a/b"), "ok"),
            // The mistake the format rules out: hashing the bytes the
            // secret's text stands for.
            case("hash_of_the_decoded_secret", "decoded", &whole("decoded"), hash(&bytes), "refused"),
            case("another_cells_host", "elsewhere", "elsewhere@other.test/secret", hash(b"secret"), "refused"),
            case("no_host", "bare", "bare/secret", hash(b"secret"), "refused"),
        ],
    })
}

fn contract(file: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../contracts")
        .join(file)
}

fn cases(file: &str) -> Vec<Value> {
    let text = std::fs::read_to_string(contract(file)).unwrap();
    let vectors: Value = serde_json::from_str(&text).unwrap();
    vectors["cases"].as_array().unwrap().clone()
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

fn key_bytes(value: &Value) -> [u8; 32] {
    unb64(text(value)).unwrap().try_into().unwrap()
}

#[test]
fn vectors_are_current() {
    let made = [
        ("signature.json", signature_vectors()),
        ("credential.json", credential_vectors()),
        ("key_package_ref.json", key_package_ref_vectors()),
        ("contact_token.json", contact_token_vectors()),
    ];
    for (file, vectors) in made {
        if std::env::var_os("FLARE_WRITE_VECTORS").is_some() {
            let mut text = serde_json::to_string_pretty(&vectors).unwrap();
            text.push('\n');
            std::fs::write(contract(file), text).unwrap();
        }
        let kept: Value =
            serde_json::from_str(&std::fs::read_to_string(contract(file)).unwrap()).unwrap();
        assert_eq!(
            kept, vectors,
            "contracts/{file} is not what this test makes"
        );
    }
}

#[test]
fn signature_vectors_hold() {
    let cases = cases("signature.json");
    assert_eq!(cases.len(), 5);
    for case in cases {
        let mut headers = HeaderMap::new();
        for (name, value) in case["headers"].as_object().unwrap() {
            let name = HeaderName::from_bytes(name.as_bytes()).unwrap();
            headers.insert(name, HeaderValue::from_str(text(value)).unwrap());
        }
        let method = Method::from_bytes(text(&case["method"]).as_bytes()).unwrap();
        let now = case["now"].as_i64().unwrap();
        let outcome = signature::parse(&method, text(&case["target_uri"]), &headers)
            .and_then(|signed| signed.verify(&key_bytes(&case["public_key"]), now));
        let outcome = match outcome {
            Ok(()) => "ok",
            Err(SignatureError::Missing) => "missing",
            Err(SignatureError::Malformed) => "malformed",
            Err(SignatureError::Components) => "components",
            Err(SignatureError::Algorithm) => "algorithm",
            Err(SignatureError::Digest) => "digest",
            Err(SignatureError::Stale) => "stale",
            Err(SignatureError::Invalid) => "invalid",
        };
        assert_eq!(outcome, text(&case["expect"]), "{}", case["name"]);
        if case["name"] == "registration_keyid_is_the_device_key" {
            let signed = signature::parse(&method, text(&case["target_uri"]), &headers);
            assert_eq!(signed.unwrap().keyid, text(&case["public_key"]));
        }

        // The digest a case carries is its body's.
        if let Some(digest) = case["headers"].get("content-digest") {
            let body = unb64(text(&case["body"])).unwrap();
            let expected = format!("sha-256=:{}:", STANDARD.encode(sha256(&body)));
            assert_eq!(text(digest), expected, "{}", case["name"]);
        }
    }
}

#[test]
fn credential_vectors_hold() {
    let cases = cases("credential.json");
    assert_eq!(cases.len(), 3);
    for case in cases {
        let name = &case["name"];
        match credential::parse_b64(text(&case["envelope"])) {
            Ok(parsed) => {
                assert_eq!(case["expect"], "ok", "{name}");
                let said = &case["credential"];
                let kind = match parsed.kind {
                    CredentialKind::Device => "device",
                    CredentialKind::Agent => "agent",
                };
                assert_eq!(kind, text(&said["kind"]), "{name}");
                assert_eq!(
                    parsed.identity_key,
                    key_bytes(&said["identity_key"]),
                    "{name}"
                );
                assert_eq!(
                    parsed.subject_key,
                    key_bytes(&said["subject_key"]),
                    "{name}"
                );
                assert_eq!(parsed.not_after, said["not_after"].as_i64(), "{name}");
            }
            Err(error) => {
                let reason = match error {
                    CredentialError::Length => "length",
                    CredentialError::Magic => "magic",
                    CredentialError::Version => "version",
                    CredentialError::Kind => "kind",
                    CredentialError::Key => "key",
                    CredentialError::Signature => "signature",
                };
                assert_eq!(reason, text(&case["expect"]), "{name}");
            }
        }
    }
}

#[test]
fn key_package_ref_vectors_hold() {
    let cases = cases("key_package_ref.json");
    assert_eq!(cases.len(), 3);
    for case in cases {
        let bytes = unb64(text(&case["key_package"])).unwrap();
        let made = key_package_ref(&bytes, text(&case["host"])).unwrap();
        assert_eq!(made, text(&case["ref"]), "{}", case["name"]);
    }
}

#[tokio::test]
async fn contact_token_vectors_hold() {
    let cases = cases("contact_token.json");
    assert_eq!(cases.len(), 5);
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    for case in cases {
        let body = json!({"selector": case["selector"], "secret_hash": case["secret_hash"], "uses": "many"});
        let registered = client
            .signed(&cell, Method::POST, "/v1/contact-tokens", Some(body))
            .await;
        assert_eq!(registered.status, StatusCode::CREATED, "{}", case["name"]);
        let answered = match cell.claim(text(&case["token"])).await.status {
            StatusCode::OK => "ok",
            StatusCode::UNAUTHORIZED => "refused",
            other => panic!("{}: {other}", case["name"]),
        };
        assert_eq!(answered, text(&case["expect"]), "{}", case["name"]);
    }
}
