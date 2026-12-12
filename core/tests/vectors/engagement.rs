//! core against contracts/engagement.json: the link, the lander, the grant,
//! the seat and the bundle (docs/guidelines/envelopes.md E7–E9;
//! docs/guidelines/agents.md A8; docs/guidelines/keys.md K13).

use ed25519_dalek::SigningKey;
use flare_core::codec::{b64url, sha256, unb64url};
use flare_core::engagement::{
    self, EngagementToken, Grant, Lander, WireError, lander_digest, seat, sign_grant, sign_lander,
    verify_grant, verify_lander,
};
use flare_core::invite::{self, Code};
use serde_json::Value;

fn contract() -> Value {
    let path = format!(
        "{}/../contracts/engagement.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    serde_json::from_str(&text).unwrap()
}

fn cases(format: &str) -> Vec<Value> {
    contract()[format]["cases"].as_array().unwrap().clone()
}

fn s<'a>(case: &'a Value, key: &str) -> &'a str {
    case[key]
        .as_str()
        .unwrap_or_else(|| panic!("{key} in {}", case["name"]))
}

fn bytes(case: &Value, key: &str) -> Vec<u8> {
    unb64url(s(case, key)).unwrap()
}

fn key32(text: &str) -> [u8; 32] {
    unb64url(text).unwrap().try_into().unwrap()
}

fn signer(role: &str) -> SigningKey {
    let keys = &contract()["keys"][role];
    let seed = s(keys, "seed_hex");
    let byte = u8::from_str_radix(&seed[..2], 16).unwrap();
    assert_eq!(seed, format!("{byte:02x}").repeat(32));
    let key = SigningKey::from_bytes(&[byte; 32]);
    assert_eq!(b64url(key.verifying_key().as_bytes()), s(keys, "public"));
    key
}

fn refusal(error: WireError) -> &'static str {
    match error {
        WireError::Length => "length",
        WireError::Format => "format",
        WireError::Key => "key",
        WireError::Signature => "signature",
        WireError::Expired => "expired",
    }
}

#[test]
fn engagement_links_read_and_build_as_the_contract_says() {
    let cases = cases("link");
    assert!(cases.len() >= 10);
    for case in cases {
        let name = s(&case, "name");
        let read = invite::read(s(&case, "link"));
        if s(&case, "expect") != "engagement" {
            // Unknown as an engagement: `/i` is still read as an invite.
            assert!(!matches!(read, Code::Engagement { .. }), "{name}");
            continue;
        }
        let token = &case["token"];
        let expected = EngagementToken {
            selector: s(token, "selector").to_owned(),
            host: s(token, "host").to_owned(),
            secret: key32(s(token, "secret")),
        };
        let key = key32(s(&case, "key"));
        assert_eq!(
            read,
            Code::Engagement {
                token: expected.clone(),
                key
            },
            "{name}"
        );
        assert_eq!(expected.secret_text(), s(token, "secret"), "{name}");
        if name == "app_link" {
            let built = engagement::link("flareaf.com", &expected, &key);
            assert_eq!(built, s(&case, "link"));
        }
    }
}

#[test]
fn landers_verify_sign_and_refuse_as_the_contract_says() {
    let sponsor = signer("sponsor");
    signer("agent");
    signer("recipient");
    let (mut ok, mut refused) = (0, 0);
    for case in cases("lander") {
        let name = s(&case, "name");
        let wire = bytes(&case, "wire");
        let expect = s(&case, "expect");
        if expect != "ok" {
            let error = verify_lander(&wire).expect_err(name);
            assert_eq!(refusal(error), expect, "{name}");
            refused += 1;
            continue;
        }
        let lander: Lander = serde_json::from_value(case["lander"].clone()).unwrap();
        let (read, key) = verify_lander(&wire).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(read, lander, "{name}");
        assert_eq!(key, *sponsor.verifying_key().as_bytes(), "{name}");
        assert_eq!(sign_lander(&sponsor, &lander).unwrap(), wire, "{name}");
        let signed = bytes(&case, "signed");
        assert_eq!(
            &signed[signed.len() - (wire.len() - 64)..],
            &wire[..wire.len() - 64]
        );
        assert_eq!(b64url(&lander_digest(&wire)), s(&case, "digest"), "{name}");
        ok += 1;
    }
    assert!(ok >= 3 && refused >= 7);
    let other = signer("other");
    let lander: Lander = serde_json::from_value(cases("lander")[0]["lander"].clone()).unwrap();
    assert_eq!(sign_lander(&other, &lander), Err(WireError::Key));
}

#[test]
fn grants_verify_sign_expire_and_refuse_as_the_contract_says() {
    let sponsor = signer("sponsor");
    let (mut ok, mut refused) = (0, 0);
    for case in cases("grant") {
        let name = s(&case, "name");
        let wire = bytes(&case, "wire");
        let now = case["now"].as_u64().unwrap();
        let read = verify_grant(&wire).and_then(|(grant, key)| {
            grant.check_open(now)?;
            Ok((grant, key))
        });
        let expect = s(&case, "expect");
        if expect != "ok" {
            assert_eq!(refusal(read.expect_err(name)), expect, "{name}");
            refused += 1;
            continue;
        }
        let grant: Grant = serde_json::from_value(case["grant"].clone()).unwrap();
        let (read, key) = read.unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(read, grant, "{name}");
        assert_eq!(key, *sponsor.verifying_key().as_bytes(), "{name}");
        assert_eq!(grant.group_id(), Some(vec![0x0b; 32]), "{name}");
        assert_eq!(sign_grant(&sponsor, &grant).unwrap(), wire, "{name}");
        assert_eq!(b64url(&sha256(&wire)), s(&case, "digest"), "{name}");
        ok += 1;
    }
    assert!(ok >= 2 && refused >= 5);
}

#[test]
fn the_seat_hashes_the_secret_bytes_under_its_domain() {
    for case in cases("seat") {
        let name = s(&case, "name");
        let token = EngagementToken {
            selector: "s".into(),
            host: "eu1.flareaf.com".into(),
            secret: key32(s(&case, "secret")),
        };
        assert_eq!(token.secret_hash(), s(&case, "secret_hash"), "{name}");
        let aad = bytes(&case, "aad");
        let opens = <[u8; 32]>::try_from(aad.as_slice())
            .is_ok_and(|aad| b64url(&seat(&aad)) == s(&case, "seat"));
        assert_eq!(opens, s(&case, "expect") == "ok", "{name}");
        if name == "ok" {
            assert_eq!(b64url(&token.seat()), s(&case, "seat"));
        }
    }
}

#[test]
fn bundles_open_only_under_their_key_and_selector() {
    let mut opened = 0;
    for case in cases("bundle") {
        let name = s(&case, "name");
        let key = key32(s(&case, "key"));
        let sealed = bytes(&case, "sealed");
        let result = engagement::open(&key, s(&case, "selector"), &sealed);
        if s(&case, "expect") != "ok" {
            assert!(result.is_err(), "{name}");
            continue;
        }
        let bundle = result.unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(&sealed[..12], bytes(&case, "nonce").as_slice(), "{name}");
        let aad = bytes(&case, "aad");
        assert_eq!(
            aad,
            [
                b"flare engagement bundle v1\0".as_slice(),
                s(&case, "selector").as_bytes()
            ]
            .concat()
        );
        let plain: Value = serde_json::from_str(s(&case, "plaintext")).unwrap();
        assert_eq!(b64url(&bundle.lander), s(&plain, "lander"), "{name}");
        assert_eq!(
            b64url(&bundle.group_info),
            s(&plain, "group_info"),
            "{name}"
        );
        assert_eq!(b64url(&bundle.tree), s(&plain, "tree"), "{name}");
        verify_lander(&bundle.lander).unwrap();
        let resealed = engagement::seal(&key, s(&case, "selector"), &bundle).unwrap();
        assert_eq!(
            engagement::open(&key, s(&case, "selector"), &resealed),
            Ok(bundle)
        );
        opened += 1;
    }
    assert_eq!(opened, 1);
}
