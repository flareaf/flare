//! core against the server's contracts: what it signs, builds and hashes
//! must be byte-for-byte what contracts/*.json say a cell accepts
//! (docs/threesix-lineage.md "Shared JSON cases"; docs/guidelines/keys.md K1,
//! K2, K3; docs/guidelines/delivery.md D11).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "vectors/cpace.rs"]
mod cpace;
#[path = "vectors/engagement.rs"]
mod engagement;
#[cfg(feature = "progressive-video")]
#[path = "vectors/progressive.rs"]
mod progressive;

use ed25519_dalek::SigningKey;
use flare_core::blob::{
    BlobError,
    crypto::{Sealer, open_bytes},
    padme::sealed_len,
};
use flare_core::codec::{b64url, sha256, unb64url};
use flare_core::credential::{self, CredentialError, Kind};
use flare_core::signing;
use flare_core::tokens::{ContactToken, delivery_token_hash, key_package_ref};
use serde_json::Value;
use std::collections::HashMap;

fn cases(name: &str) -> Vec<Value> {
    let path = format!("{}/../contracts/{name}", env!("CARGO_MANIFEST_DIR"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let doc: Value = serde_json::from_str(&text).unwrap();
    doc["cases"].as_array().unwrap().clone()
}

fn s<'a>(case: &'a Value, key: &str) -> &'a str {
    case[key]
        .as_str()
        .unwrap_or_else(|| panic!("{key} in {case}"))
}

fn seed(byte: u8) -> SigningKey {
    SigningKey::from_bytes(&[byte; 32])
}

/// Reads `name="value"` or `name=value` out of a Signature-Input.
fn param(input: &str, name: &str) -> String {
    let at = input.find(&format!(";{name}=")).unwrap() + name.len() + 2;
    let rest = &input[at..];
    let end = rest.find(';').unwrap_or(rest.len());
    rest[..end].trim_matches('"').to_owned()
}

#[test]
fn signatures_match_every_accepted_case() {
    let device = seed(0x08);
    let mut checked = 0;
    for case in cases("signature.json") {
        if s(&case, "expect") != "ok" {
            continue;
        }
        let headers = &case["headers"];
        let input = s(headers, "signature-input");
        let body = unb64url(s(&case, "body")).unwrap();
        let signed = signing::sign_request(
            &device,
            &param(input, "keyid"),
            s(&case, "method"),
            s(&case, "target_uri"),
            (!body.is_empty()).then_some(body.as_slice()),
            (
                param(input, "created").parse().unwrap(),
                &param(input, "nonce"),
            ),
        );
        assert_eq!(signed.signature_input, input, "{}", s(&case, "name"));
        assert_eq!(
            signed.signature,
            s(headers, "signature"),
            "{}",
            s(&case, "name")
        );
        assert_eq!(
            signed.content_digest.as_deref(),
            headers["content-digest"].as_str(),
            "{}",
            s(&case, "name")
        );
        checked += 1;
    }
    assert_eq!(checked, 3);
}

#[test]
fn credentials_build_and_verify_as_the_contract_says() {
    let identity = seed(0x07);
    let device = seed(0x08).verifying_key();
    for case in cases("credential.json") {
        let envelope = unb64url(s(&case, "envelope")).unwrap();
        let verified = credential::verify(&envelope);
        match s(&case, "expect") {
            "ok" => {
                let said = &case["credential"];
                let verified = verified.unwrap();
                assert_eq!(b64url(&verified.identity_key), s(said, "identity_key"));
                assert_eq!(b64url(&verified.subject_key), s(said, "subject_key"));
                assert_eq!(verified.not_after, said["not_after"].as_u64());
                if verified.kind == Kind::Device && verified.subject_key == *device.as_bytes() {
                    let built = credential::build(&identity, &device, Kind::Device, None);
                    assert_eq!(built, envelope, "build is deterministic");
                }
            }
            "signature" => assert_eq!(verified, Err(CredentialError::Signature)),
            other => panic!("unexpected expectation {other}"),
        }
    }
}

#[test]
fn contact_tokens_hash_their_secret_text() {
    for case in cases("contact_token.json") {
        let token = ContactToken::parse(s(&case, "token"));
        let accepted = token.as_ref().is_some_and(|token| {
            token.host == "cell.test" && token.secret_hash() == s(&case, "secret_hash")
        });
        assert_eq!(accepted, s(&case, "expect") == "ok", "{}", s(&case, "name"));
        if let Some(token) = token {
            assert_eq!(token.text(), s(&case, "token"));
        }
    }
}

#[test]
fn key_package_references_and_delivery_token_hashes() {
    for case in cases("key_package_ref.json") {
        let bytes = unb64url(s(&case, "key_package")).unwrap();
        assert_eq!(key_package_ref(&bytes, s(&case, "host")), s(&case, "ref"));
    }
    for case in cases("delivery_token.json") {
        let Some(token) = unb64url(s(&case, "token")) else {
            continue;
        };
        let accepted = token.len() == 32
            && delivery_token_hash(&token) == s(&case, "delivery_token_hash")
            && case["authorization"].as_str() == Some(&format!("Bearer {}", b64url(&token)));
        assert_eq!(accepted, s(&case, "expect") == "ok", "{}", s(&case, "name"));
    }
}

#[test]
fn blob_streams_match_every_case() {
    let cases = cases("blob_stream.json");
    let mut streams = HashMap::new();
    let mut checked = 0;
    for case in cases.iter().filter(|case| s(case, "expect") == "ok") {
        let name = s(case, "name");
        let key = unb64url(s(case, "file_key")).unwrap().try_into().unwrap();
        let nonce = unb64url(s(case, "nonce")).unwrap().try_into().unwrap();
        let n = case["plaintext_length"].as_u64().unwrap();
        let plain: Vec<u8> = (0..n).map(|i| (i % 251) as u8).collect();
        let mut sealer = Sealer::new(&key, nonce, n);
        let mut stream = Vec::new();
        for piece in plain.chunks(65_536) {
            stream.extend(sealer.push(piece));
        }
        stream.extend(sealer.finish().unwrap());
        let total = case["stream_length"].as_u64().unwrap();
        assert_eq!(sealed_len(n), total, "{name}");
        assert_eq!(stream.len() as u64, total, "{name}");
        assert_eq!(b64url(&sha256(&stream)), s(case, "stream_sha256"), "{name}");
        if let Some(expected) = case["stream"].as_str() {
            assert_eq!(b64url(&stream), expected, "{name}");
        }
        assert_eq!(open_bytes(&stream, &key).unwrap(), plain, "{name}");
        streams.insert(name, (stream, key));
        checked += 1;
    }
    for case in cases.iter().filter(|case| s(case, "expect") == "refused") {
        let (stream, key) = &streams[s(case, "from")];
        let mut changed = stream.clone();
        let (op, args) = s(case, "change").split_once(':').unwrap();
        match op {
            "flip" => changed[args.parse::<usize>().unwrap()] ^= u8::MAX,
            "truncate" => changed.truncate(args.parse().unwrap()),
            "swap" => {
                let (a, b) = args.split_once(',').unwrap();
                let offset = |i: &str| 16 + (65_536 + 16) * i.parse::<usize>().unwrap();
                for i in 0..(65_536 + 16) {
                    changed.swap(offset(a) + i, offset(b) + i);
                }
            }
            _ => panic!("unknown change: {op}"),
        }
        assert_eq!(
            open_bytes(&changed, key),
            Err(BlobError::Tampered),
            "{}",
            s(case, "name")
        );
        checked += 1;
    }
    assert_eq!(checked, 8);
    // The optional commitments over the same streams (envelopes.md E12).
    #[cfg(feature = "progressive-video")]
    {
        let path = format!(
            "{}/../contracts/blob_stream.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let contract = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        progressive::check(&contract);
    }
}

#[test]
fn blob_streams_reject_mismatched_source_length() {
    let key = [8; 32];
    let mut short = Sealer::new(&key, [1; 16], 2);
    short.push(b"a");
    assert_eq!(short.finish(), Err(BlobError::Tampered));
    let mut long = Sealer::new(&key, [2; 16], 1);
    long.push(b"a");
    long.push(b"b");
    assert_eq!(long.finish(), Err(BlobError::Tampered));
}
