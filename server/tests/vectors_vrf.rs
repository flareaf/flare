//! The VRF against `contracts/vrf.json` (docs/guidelines/keys.md K5, K6;
//! RFC 9381 §5.5, Appendix B.3): ECVRF-EDWARDS25519-SHA512-TAI as the
//! directory proves a slot and every client verifies it. The RFC's three
//! examples are written from the RFC's text, not from this crate. With
//! `FLARE_WRITE_VECTORS=1`, `vrf_vectors_are_current` writes the file;
//! without it the file must hold what this one makes.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::PathBuf;

use flare_server::auth::tokens::{b64, unb64};
use flare_server::keylog::leaf::{account_input, handle_input, slot_of};
use flare_vrf::{PublicKey, SecretKey};
use serde_json::{Value, json};

const FILE: &str = "vrf.json";

const VRF_FORMAT: &str = "ECVRF-EDWARDS25519-SHA512-TAI (RFC 9381 §5, §5.5; docs/guidelines/keys.md K5, K6): suite \
0x03, edwards25519, SHA-512, try-and-increment hashing to the curve salted with the public key, nonces as RFC 8032, and \
validate_key on: a public key of small order is refused. A secret_key is the 32-byte seed of RFC 8032 §5.1.5; a public_key \
is 32 bytes and must decode as RFC 8032 §5.1.3 says (a y at or above p, or an x of 0 with its sign bit set, is refused); a \
proof is 80 bytes, Gamma (32) then c (16, little-endian) then s (32, little-endian, refused at or above q); an output \
(beta) is 64 bytes. alpha is the VRF input: for Flare, \"flare kt handle v2\" and a zero byte then the handle's UTF-8 bytes, \
or \"flare kt account v2\" and a zero byte then the 32-byte identity key. A leaf's slot is the first 32 bytes of the \
output. Every byte string is base64url without padding. expect is ok (the proof verifies under public_key for alpha \
and gives output; with a secret_key, proving alpha gives proof and output) or refused (the public key or the proof is \
refused). Each refused case is refused by its one check alone: s_not_reduced is Example 16's proof with s + q, \
which a verifier that reduces s instead of refusing it accepts; small_order_identity and small_order_eight carry proofs \
(Gamma the identity, s = 1, alpha empty) that verify for those keys when validate_key is skipped. rfc9381_16 to \
rfc9381_18 are RFC 9381 Appendix B.3's Examples 16 to 18; flare_handle and flare_account use the test key whose seed is \
32 bytes of 0x09.";

/// SK, PK, alpha, pi and beta of RFC 9381 Appendix B.3, Examples 16 to 18.
const EXAMPLES: [(&str, [&str; 5]); 3] = [
    (
        "rfc9381_16",
        [
            "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
            "",
            "8657106690b5526245a92b003bb079ccd1a92130477671f6fc01ad16f26f723f26f8a57ccaed74ee1b190bed1f479d9727d2d0f9b005a6e456a35d4fb0daab1268a1b0db10836d9826a528ca76567805",
            "90cf1df3b703cce59e2a35b925d411164068269d7b2d29f3301c03dd757876ff66b71dda49d2de59d03450451af026798e8f81cd2e333de5cdf4f3e140fdd8ae",
        ],
    ),
    (
        "rfc9381_17",
        [
            "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb",
            "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
            "72",
            "f3141cd382dc42909d19ec5110469e4feae18300e94f304590abdced48aed5933bf0864a62558b3ed7f2fea45c92a465301b3bbf5e3e54ddf2d935be3b67926da3ef39226bbc355bdc9850112c8f4b02",
            "eb4440665d3891d668e7e0fcaf587f1b4bd7fbfe99d0eb2211ccec90496310eb5e33821bc613efb94db5e5b54c70a848a0bef4553a41befc57663b56373a5031",
        ],
    ),
    (
        "rfc9381_18",
        [
            "c5aa8df43f9f837bedb7442f31dcb7b166d38535076f094b85ce3a2e0b4458f7",
            "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025",
            "af82",
            "9bc0f79119cc5604bf02d23b4caede71393cedfbb191434dd016d30177ccbf8096bb474e53895c362d8628ee9f9ea3c0e52c7a5c691b6c18c9979866568add7a2d41b00b05081ed0f58ee5e31b3a970e",
            "645427e5d00c62a23fb703732fa5d892940935942101e456ecca7bb217c61c452118fec1219202a0edcf038bb6373241578be7217ba85a2687f7a0310b2df19f",
        ],
    ),
];

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

/// A case the test key proves.
fn flare_case(name: &str, alpha: &[u8]) -> Value {
    let secret = SecretKey::from_seed(&[0x09; 32]);
    let (proof, output) = secret.prove(alpha).unwrap();
    json!({"name": name, "secret_key": b64(&[0x09; 32]), "public_key": b64(&secret.public().to_bytes()),
        "alpha": b64(alpha), "proof": b64(&proof), "output": b64(&output), "slot": b64(&slot_of(&output)), "expect": "ok"})
}

fn refused(name: &str, public_key: &[u8], alpha: &[u8], proof: &[u8]) -> Value {
    json!({"name": name, "public_key": b64(public_key), "alpha": b64(alpha), "proof": b64(proof), "expect": "refused"})
}

fn vrf_vectors() -> Value {
    let mut cases = Vec::new();
    for (name, [sk, pk, alpha, pi, beta]) in EXAMPLES {
        let [sk, pk, alpha, pi, beta] = [sk, pk, alpha, pi, beta].map(unhex);
        cases.push(json!({"name": name, "secret_key": b64(&sk), "public_key": b64(&pk), "alpha": b64(&alpha),
            "proof": b64(&pi), "output": b64(&beta), "expect": "ok"}));
    }
    cases.push(flare_case("flare_handle", &handle_input("sam")));
    cases.push(flare_case("flare_account", &account_input(&[0x01; 32])));
    let [_, pk, alpha, pi, _] = EXAMPLES[0].1.map(unhex);
    let mut changed = pi.clone();
    changed[40] ^= 1;
    cases.push(refused("proof_changed", &pk, &alpha, &changed));
    // s + q is `s` written again: a verifier that reduces `s` instead of refusing it accepts this
    // proof of Example 16 (`s = q` is 0, and fails the challenge whether or not it is refused).
    let mut s_plus_q = pi.clone();
    s_plus_q[48..].copy_from_slice(&unhex(
        "14a6c656cb68b83c2d4055f28ed48a2768a1b0db10836d9826a528ca76567815",
    ));
    cases.push(refused("s_not_reduced", &pk, &alpha, &s_plus_q));
    // Proofs that verify for a key of small order once `validate_key` is skipped: Gamma the
    // identity, s = 1, c the challenge those make (alpha empty).
    let identity = unhex("0100000000000000000000000000000000000000000000000000000000000000");
    let forged = unhex(
        "01000000000000000000000000000000000000000000000000000000000000002710017d2239b37da6240de828b706620100000000000000000000000000000000000000000000000000000000000000",
    );
    cases.push(refused("small_order_identity", &identity, &alpha, &forged));
    let eight = unhex("c7176a703d4dd84fba3c0b760d10670f2a2053fa2c39ccc64ec7fd7792ac037a");
    let forged = unhex(
        "0100000000000000000000000000000000000000000000000000000000000000835881804abc985a638faaa711c1cd220100000000000000000000000000000000000000000000000000000000000000",
    );
    cases.push(refused("small_order_eight", &eight, &alpha, &forged));
    let mut gamma = pi.clone();
    gamma[..32].copy_from_slice(&unhex(
        "edffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
    ));
    cases.push(refused("gamma_not_canonical", &pk, &alpha, &gamma));
    json!({"format": VRF_FORMAT, "cases": cases})
}

fn contract() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../contracts")
        .join(FILE)
}

fn bytes(value: &Value) -> Vec<u8> {
    unb64(value.as_str().unwrap()).unwrap()
}

#[test]
fn vrf_vectors_are_current() {
    let made = vrf_vectors();
    if std::env::var_os("FLARE_WRITE_VECTORS").is_some() {
        let mut text = serde_json::to_string_pretty(&made).unwrap();
        text.push('\n');
        std::fs::write(contract(), text).unwrap();
    }
    let kept: Value = serde_json::from_str(&std::fs::read_to_string(contract()).unwrap()).unwrap();
    assert_eq!(kept, made, "contracts/{FILE} is not what this test makes");
}

#[test]
fn vrf_vectors_hold() {
    let kept: Value = serde_json::from_str(&std::fs::read_to_string(contract()).unwrap()).unwrap();
    let cases = kept["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 10);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let alpha = bytes(&case["alpha"]);
        let proof: [u8; 80] = bytes(&case["proof"]).try_into().unwrap();
        let public: [u8; 32] = bytes(&case["public_key"]).try_into().unwrap();
        let output = PublicKey::from_bytes(&public).and_then(|key| key.verify(&alpha, &proof));
        if case["expect"] == "refused" {
            assert_eq!(output, None, "{name}");
            continue;
        }
        assert_eq!(
            output.map(Vec::from),
            Some(bytes(&case["output"])),
            "{name}"
        );
        let seed: [u8; 32] = bytes(&case["secret_key"]).try_into().unwrap();
        let secret = SecretKey::from_seed(&seed);
        assert_eq!(secret.public().to_bytes(), public, "{name}");
        let (made, beta) = secret.prove(&alpha).unwrap();
        assert_eq!(
            (made, Vec::from(beta)),
            (proof, bytes(&case["output"])),
            "{name}"
        );
        if let Some(slot) = case.get("slot") {
            assert_eq!(bytes(slot), beta[..32], "{name}");
        }
    }
}
