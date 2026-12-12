//! The engagement formats against `contracts/engagement.json`
//! (docs/guidelines/envelopes.md E7, E8, E9; docs/guidelines/agents.md A8;
//! docs/guidelines/keys.md K13): the link, the signed lander and grant, the
//! seat and the sealed bundle, made here from fixed test keys for the core
//! crate and the site page to test against. The cell reads none of them; the
//! checks below are a reference reader so every case's `expect` is what a
//! reader following the rules gets. With `FLARE_WRITE_VECTORS=1`,
//! `engagement_vectors_are_current` writes the file; without it the file
//! must hold what this one makes.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "vectors/engagement.rs"]
mod engagement;

use std::path::PathBuf;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use ed25519_dalek::{Signature, VerifyingKey};
use engagement::*;
use flare_server::auth::tokens::{b64, sha256, unb64};
use serde_json::Value;

const FILE: &str = "engagement.json";

fn contract() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../contracts")
        .join(FILE)
}

fn kept() -> Value {
    serde_json::from_str(&std::fs::read_to_string(contract()).unwrap()).unwrap()
}

fn cases<'a>(doc: &'a Value, section: &str) -> &'a Vec<Value> {
    doc[section]["cases"].as_array().unwrap()
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

#[test]
fn engagement_vectors_are_current() {
    let made = vectors();
    if std::env::var_os("FLARE_WRITE_VECTORS").is_some() {
        let mut text = serde_json::to_string_pretty(&made).unwrap();
        text.push('\n');
        std::fs::write(contract(), text).unwrap();
    }
    assert_eq!(kept(), made, "contracts/{FILE} is not what this test makes");
}

/// Selector, host, secret and key.
type Link = (String, String, Vec<u8>, Vec<u8>);

/// A link as E7 reads it: the token's parts and the key, or `unknown`.
fn read_link(link: &str) -> Result<Link, &'static str> {
    let rest = link
        .strip_prefix("https://")
        .and_then(|rest| rest.split_once('/'))
        .filter(|(host, _)| !host.is_empty())
        .map(|(_, rest)| rest)
        .or_else(|| link.strip_prefix("flare://"))
        .ok_or("unknown")?;
    let fragment = rest.strip_prefix("e#").ok_or("unknown")?;
    let (mut token, mut key) = (None, None);
    for pair in fragment.split('&') {
        match pair.split_once('=') {
            Some(("t", value)) => token = Some(value),
            Some(("k", value)) => key = Some(value),
            _ => {}
        }
    }
    let (selector, rest) = token.ok_or("unknown")?.split_once('@').ok_or("unknown")?;
    let (host, secret) = rest.split_once('/').ok_or("unknown")?;
    let selector_ok = (1..=64).contains(&selector.len())
        && selector
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    let secret = unb64(secret).filter(|s| s.len() == 32);
    let key = key.and_then(unb64).filter(|k| k.len() == 32);
    match (selector_ok && !host.is_empty(), secret, key) {
        (true, Some(secret), Some(key)) => Ok((selector.into(), host.into(), secret, key)),
        _ => Err("unknown"),
    }
}

#[test]
fn link_vectors_hold() {
    let doc = kept();
    let cases = cases(&doc, "link");
    assert_eq!(cases.len(), 11);
    for case in cases {
        let name = &case["name"];
        match read_link(text(&case["link"])) {
            Ok((selector, host, secret, key)) => {
                assert_eq!(case["expect"], "engagement", "{name}");
                let token = &case["token"];
                assert_eq!(selector, text(&token["selector"]), "{name}");
                assert_eq!(host, text(&token["host"]), "{name}");
                assert_eq!(b64(&secret), text(&token["secret"]), "{name}");
                assert_eq!(b64(&key), text(&case["key"]), "{name}");
            }
            Err(reason) => assert_eq!(reason, text(&case["expect"]), "{name}"),
        }
    }
}

/// E8 and A8's reader: length, version, the JSON, its sponsor, the
/// signature over the domain, then (a grant) its end.
fn read_signed(domain: &[u8], max: usize, wire: &[u8], now: Option<u64>) -> &'static str {
    if !(HEADER + SIGNATURE..=max).contains(&wire.len()) {
        return "length";
    }
    if wire[0] != VERSION {
        return "format";
    }
    let len = usize::from(u16::from_be_bytes([wire[1], wire[2]]));
    if wire.len() != HEADER + len + SIGNATURE {
        return "length";
    }
    let Ok(json) = serde_json::from_slice::<Value>(&wire[HEADER..HEADER + len]) else {
        return "format";
    };
    let fields = if domain == LANDER {
        LANDER_FIELDS
    } else {
        GRANT_FIELDS
    };
    let object = json.as_object().unwrap();
    if json["v"] != 1
        || object.len() != fields.len()
        || fields.iter().any(|f| !object.contains_key(*f))
    {
        return "format";
    }
    let sponsor = json["sponsor"].as_str().and_then(unb64);
    let Some(Ok(sponsor)) = sponsor.map(|s| <[u8; 32]>::try_from(s.as_slice())) else {
        return "key";
    };
    let Ok(sponsor) = VerifyingKey::from_bytes(&sponsor) else {
        return "key";
    };
    let signature = Signature::from_slice(&wire[HEADER + len..]).unwrap();
    let signed = [domain, &wire[..HEADER + len]].concat();
    if sponsor.verify_strict(&signed, &signature).is_err() {
        return "signature";
    }
    match (now, json["closes_at"].as_u64()) {
        (Some(now), Some(closes_at)) if now >= closes_at => "expired",
        _ => "ok",
    }
}

fn signed_vectors_hold(section: &str, domain: &[u8], max: usize, count: usize) {
    let doc = kept();
    let cases = cases(&doc, section);
    assert_eq!(cases.len(), count);
    for case in cases {
        let name = &case["name"];
        let wire = unb64(text(&case["wire"])).unwrap();
        let outcome = read_signed(domain, max, &wire, case["now"].as_u64());
        assert_eq!(outcome, text(&case["expect"]), "{name}");
        if outcome == "ok" {
            let len = wire.len() - SIGNATURE;
            assert_eq!(
                unb64(text(&case["signed"])).unwrap(),
                [domain, &wire[..len]].concat()
            );
            assert_eq!(text(&case["digest"]), b64(&sha256(&wire)), "{name}");
            let said: Value = serde_json::from_slice(&wire[HEADER..len]).unwrap();
            assert_eq!(said, case[section], "{name}");
        }
    }
}

#[test]
fn lander_vectors_hold() {
    signed_vectors_hold("lander", LANDER, MAX_LANDER, 10);
}

#[test]
fn grant_vectors_hold() {
    signed_vectors_hold("grant", GRANT, MAX_GRANT, 7);
}

#[test]
fn seat_vectors_hold() {
    let doc = kept();
    let cases = cases(&doc, "seat");
    assert_eq!(cases.len(), 4);
    for case in cases {
        let name = &case["name"];
        let secret = text(&case["secret"]);
        assert_eq!(
            text(&case["secret_hash"]),
            b64(&sha256(secret.as_bytes())),
            "{name}"
        );
        let aad = unb64(text(&case["aad"])).unwrap();
        let seat = unb64(text(&case["seat"])).unwrap();
        let held = sha256(&[SEAT, &aad].concat()).as_slice() == seat.as_slice();
        let outcome = if held { "ok" } else { "refused" };
        assert_eq!(outcome, text(&case["expect"]), "{name}");
    }
}

#[test]
fn bundle_vectors_hold() {
    let doc = kept();
    let cases = cases(&doc, "bundle");
    assert_eq!(cases.len(), 5);
    for case in cases {
        let name = &case["name"];
        let key = unb64(text(&case["key"])).unwrap();
        let sealed = unb64(text(&case["sealed"])).unwrap();
        let aad = [BUNDLE, text(&case["selector"]).as_bytes()].concat();
        let opened = (sealed.len() >= NONCE + TAG)
            .then(|| {
                let cipher = Aes256Gcm::new_from_slice(&key).unwrap();
                let nonce = Nonce::from_slice(&sealed[..NONCE]);
                let payload = Payload {
                    msg: &sealed[NONCE..],
                    aad: &aad,
                };
                cipher.decrypt(nonce, payload).ok()
            })
            .flatten();
        match opened {
            Some(plaintext) => {
                assert_eq!(case["expect"], "ok", "{name}");
                assert_eq!(text(&case["aad"]), b64(&aad), "{name}");
                assert_eq!(text(&case["nonce"]), b64(&sealed[..NONCE]), "{name}");
                assert_eq!(
                    std::str::from_utf8(&plaintext).unwrap(),
                    text(&case["plaintext"])
                );
                let bundle: Value = serde_json::from_slice(&plaintext).unwrap();
                let lander = unb64(text(&bundle["lander"])).unwrap();
                assert_eq!(
                    read_signed(LANDER, MAX_LANDER, &lander, None),
                    "ok",
                    "{name}"
                );
                let fields: Vec<_> = bundle.as_object().unwrap().keys().collect();
                assert_eq!(fields, ["group_info", "lander", "tree"], "{name}");
                assert!(bundle["tree"].is_string(), "{name}");
            }
            None => assert_eq!(case["expect"], "refused", "{name}"),
        }
    }
}
