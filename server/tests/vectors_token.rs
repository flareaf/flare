//! The delivery token against `contracts/delivery_token.json`
//! (docs/guidelines/delivery.md D9, D16; docs/threesix-lineage.md "Kept as
//! is"): the cases the core crate and the app test against too, made here
//! from fixed bytes. With `FLARE_WRITE_VECTORS=1`,
//! `delivery_token_vectors_are_current` writes the file; without it the
//! file must hold what this one makes.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::path::PathBuf;

use axum::http::{Method, StatusCode, header};
use flare_server::auth::tokens::{b64, sha256};
use serde_json::{Value, json};
use support::client::{TestClient, b64url, post_json, random_bytes};
use support::group::token_hash;
use support::{TestCell, key_package_ref};

const FILE: &str = "delivery_token.json";

const DELIVERY_TOKEN_FORMAT: &str = "Delivery tokens (docs/guidelines/delivery.md D9, D16): a group's delivery token for an \
epoch is MLS-Exporter(\"flare delivery token\", \"\", 32) of that epoch: the label is those 20 ASCII bytes, the context is \
empty and the length is 32 bytes. A send or a commit carries it as Authorization: Bearer <token>, the 32 bytes in base64url \
without padding. The cell is given the token's hash: delivery_token_hash when the group is made, next_delivery_token_hash in the commit that begins the epoch: \
the SHA-256 of the 32 bytes, in base64url without padding, and not of the base64url text. The next epoch's token is the \
exporter of the pending commit, and the client merges that commit only when the cell answers 200. In a case, token is the \
32 bytes in base64url without padding, authorization is the header a client sends, delivery_token_hash is what the cell is \
given, and expect is ok when a group made with that hash takes a commit sent with that header, or refused when it is \
answered 401. The tokens are test bytes, not exporter outputs.";

fn delivery_token_vectors() -> Value {
    let case = |name: &str, bytes: &[u8], authorization: String, hash: String, expect: &str| json!({"name": name, "token": b64(bytes), "authorization": authorization, "delivery_token_hash": hash, "expect": expect});
    let bearer = |bytes: &[u8]| format!("Bearer {}", b64(bytes));
    let hash = |hashed: &[u8]| b64(&sha256(hashed));
    let zeros = [0u8; 32];
    let counting: Vec<u8> = (0..32).collect();
    // Bytes whose base64url uses both of its own characters, `-` and `_`.
    let url_safe: Vec<u8> = [0xfb, 0xff, 0xbf].into_iter().cycle().take(32).collect();
    let text = b64(&counting);
    json!({
        "format": DELIVERY_TOKEN_FORMAT,
        "cases": [
            case("zeros", &zeros, bearer(&zeros), hash(&zeros), "ok"),
            case("counting", &counting, bearer(&counting), hash(&counting), "ok"),
            case("url_safe_alphabet", &url_safe, bearer(&url_safe), hash(&url_safe), "ok"),
            // The mistake the format rules out: hashing the token's text.
            case("hash_of_the_text", &counting, bearer(&counting), hash(text.as_bytes()), "refused"),
            case("padded", &counting, format!("Bearer {text}="), hash(&counting), "refused"),
        ],
    })
}

fn contract() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../contracts")
        .join(FILE)
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

#[test]
fn delivery_token_vectors_are_current() {
    let made = delivery_token_vectors();
    if std::env::var_os("FLARE_WRITE_VECTORS").is_some() {
        let mut text = serde_json::to_string_pretty(&made).unwrap();
        text.push('\n');
        std::fs::write(contract(), text).unwrap();
    }
    let kept: Value = serde_json::from_str(&std::fs::read_to_string(contract()).unwrap()).unwrap();
    assert_eq!(kept, made, "contracts/{FILE} is not what this test makes");
}

#[tokio::test]
async fn delivery_token_vectors_hold() {
    let kept: Value = serde_json::from_str(&std::fs::read_to_string(contract()).unwrap()).unwrap();
    let cases = kept["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 5);
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    for case in cases {
        let member_ref = key_package_ref(&random_bytes(64), &cell.host);
        let body =
            json!({"delivery_token_hash": case["delivery_token_hash"], "member_ref": member_ref});
        let made = client
            .signed(&cell, Method::POST, "/v1/groups", Some(body))
            .await;
        assert_eq!(made.status, StatusCode::CREATED, "{}", case["name"]);
        let path = format!("/v1/groups/{}/commits", text(&made.json()["group_id"]));
        let next = token_hash(&random_bytes(32).try_into().unwrap());
        let commit = json!({"epoch": 0, "commit": b64url(&random_bytes(48)), "welcomes": [], "removed": [], "next_delivery_token_hash": next});
        let mut request = post_json(&path, &commit);
        let headers = request.headers_mut();
        let authorization = text(&case["authorization"]).parse().unwrap();
        headers.insert(header::AUTHORIZATION, authorization);
        headers.insert(
            "idempotency-key",
            b64url(&random_bytes(16)).parse().unwrap(),
        );
        let answered = match cell.send(request).await.status {
            StatusCode::OK => "ok",
            StatusCode::UNAUTHORIZED => "refused",
            other => panic!("{}: {other}", case["name"]),
        };
        assert_eq!(answered, text(&case["expect"]), "{}", case["name"]);
    }
}
