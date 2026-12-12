//! Named checks for the committed key log and RFC 9381 vectors
//! (docs/guidelines/keys.md K5, K6; contracts/key_log.json and contracts/vrf.json).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod edge;

use ed25519_dalek::{Signer, SigningKey, VerifyingKey};
use flare_vrf::{PublicKey, SecretKey};
use serde_json::Value;

use super::leaf::{self, Leaf};
use super::tree::{self, Hash};
use super::verify::head_message;
use super::*;
use crate::codec::{b64url, unb64url};

const KEY_LOG: &str = include_str!("../../../contracts/key_log.json");
const VRF: &str = include_str!("../../../contracts/vrf.json");
const AS_OF: u64 = 1_800_000_000;
const DATE: &str = "2027-01-15T08:00:00Z";

fn cases(json: &str) -> Vec<Value> {
    serde_json::from_str::<Value>(json).unwrap()["cases"]
        .as_array()
        .unwrap()
        .clone()
}

fn case(json: &str, name: &str) -> Value {
    cases(json)
        .into_iter()
        .find(|record| record["name"] == name)
        .unwrap()
}

fn s<'a>(case: &'a Value, name: &str) -> &'a str {
    case[name].as_str().unwrap()
}

fn b<const N: usize>(case: &Value, name: &str) -> [u8; N] {
    bytes(s(case, name)).unwrap()
}

fn number(case: &Value, name: &str) -> u64 {
    case[name].as_u64().unwrap()
}

fn texts(case: &Value, name: &str) -> Vec<String> {
    serde_json::from_value(case[name].clone()).unwrap()
}

fn hashes(case: &Value, name: &str) -> Vec<Hash> {
    texts(case, name)
        .iter()
        .map(|text| bytes(text).unwrap())
        .collect()
}

fn signing_key() -> SigningKey {
    SigningKey::from_bytes(&[7; 32])
}

fn vrf() -> PublicKey {
    PublicKey::from_bytes(&b(&case(VRF, "flare_handle"), "public_key")).unwrap()
}

fn trust() -> Trust {
    Trust::new(signing_key().verifying_key(), vrf())
}

fn signed(size: u64, root: Hash, date: &str) -> LogHead {
    let signature = signing_key().sign(&head_message(
        size,
        &root,
        crate::clock::rfc3339(date).unwrap(),
    ));
    LogHead {
        size,
        root: b64url(&root),
        as_of: date.into(),
        signature: b64url(&signature.to_bytes()),
        consistency: Vec::new(),
        vrf_key: b64url(&vrf().to_bytes()),
    }
}

fn contract_head() -> LogHead {
    let vector = case(KEY_LOG, "head");
    LogHead {
        size: number(&vector, "size"),
        root: s(&vector, "root").into(),
        as_of: DATE.into(),
        signature: s(&vector, "signature").into(),
        consistency: Vec::new(),
        vrf_key: b64url(&vrf().to_bytes()),
    }
}

fn lookup(vector: &Value) -> HandleRecord {
    HandleRecord {
        handle: s(vector, "handle").into(),
        identity_key: s(vector, "identity_key").into(),
        home: "fixture.invalid".into(),
        log_proof: LogProof {
            head: LogHead {
                size: number(vector, "size"),
                root: s(vector, "root").into(),
                vrf_key: s(vector, "vrf_key").into(),
                ..contract_head()
            },
            index: number(vector, "index"),
            inclusion: texts(vector, "path"),
            vrf_proof: s(vector, "vrf_proof").into(),
            opening: s(vector, "opening").into(),
        },
    }
}

fn frontier_for(hashes: impl IntoIterator<Item = Hash>) -> Vec<Hash> {
    let mut frontier = Vec::new();
    for (at, hash) in hashes.into_iter().enumerate() {
        tree::append(at as u64, &mut frontier, hash).unwrap();
    }
    frontier
}

fn check_log(record: &Value) {
    match s(record, "kind") {
        "root" => {
            let hashes = texts(record, "leaves")
                .iter()
                .map(|body| tree::leaf_hash(&unb64url(body).unwrap()))
                .collect::<Vec<_>>();
            assert_eq!(
                b64url(&tree::root(&frontier_for(hashes))),
                s(record, "root")
            );
        }
        "inclusion" => assert_eq!(
            tree::verify_inclusion(
                number(record, "index"),
                number(record, "size"),
                &tree::leaf_hash(&unb64url(s(record, "leaf")).unwrap()),
                &hashes(record, "path"),
                &b(record, "root"),
            ),
            s(record, "expect") == "ok"
        ),
        "consistency" => assert_eq!(
            tree::verify_consistency(
                number(record, "first"),
                number(record, "second"),
                &b(record, "first_root"),
                &b(record, "second_root"),
                &hashes(record, "proof"),
            ),
            s(record, "expect") == "ok"
        ),
        "head" => {
            let message = head_message(
                number(record, "size"),
                &b(record, "root"),
                number(record, "as_of"),
            );
            assert_eq!(b64url(&message), s(record, "message"));
            let trust = Trust::new(
                VerifyingKey::from_bytes(&b(record, "public_key")).unwrap(),
                vrf(),
            );
            let head = contract_head();
            assert!(trust.verify_head(&head, &head, AS_OF).is_some());
        }
        "leaf" => {
            let kind = u8::try_from(number(record, "leaf_kind")).unwrap();
            let commitment = if kind == leaf::KEY {
                vrf().to_bytes()
            } else if record.get("opening").is_none() {
                assert_eq!(kind, leaf::TOMBSTONE);
                [0; 32]
            } else if kind == leaf::TOMBSTONE {
                leaf::tombstone_commitment(&b(record, "opening"), &b(record, "identity_key"))
            } else {
                leaf::commitment(&b(record, "opening"), &b(record, "identity_key"))
            };
            let leaf = Leaf {
                kind,
                slot: b(record, "slot"),
                commitment,
            };
            let wire = leaf.wire();
            assert_eq!(b64url(&commitment), s(record, "commitment"));
            assert_eq!(b64url(&wire), s(record, "wire"));
            assert_eq!(b64url(&Leaf::data(&wire)), s(record, "data"));
            assert_eq!(b64url(&leaf.hash()), s(record, "hash"));
            assert_eq!(Leaf::from_wire(&wire).unwrap().wire(), wire);
        }
        "commitment" => {
            let opening = b(record, "opening");
            let key = b(record, "identity_key");
            assert_eq!(
                b64url(&leaf::commitment(&opening, &key)),
                s(record, "commitment")
            );
            assert_eq!(
                b64url(&leaf::tombstone_commitment(&opening, &key)),
                s(record, "tombstone")
            );
        }
        "lookup" => {
            let found = trust().verify_lookup(
                &lookup(record),
                s(record, "handle"),
                &contract_head(),
                AS_OF,
            );
            if s(record, "expect") == "ok" {
                let found = found.unwrap();
                assert_eq!(found.identity_key, b(record, "identity_key"));
                assert_eq!(found.slot, b(&case(VRF, "flare_handle"), "slot"));
                assert_eq!(found.index, number(record, "index"));
            } else {
                assert!(found.is_none());
            }
        }
        "frontier" => {
            let mut frontier = hashes(record, "frontier");
            let mut at = number(record, "start");
            for wire in texts(record, "leaves") {
                tree::append(at, &mut frontier, Leaf::hash_wire(&bytes(&wire).unwrap())).unwrap();
                at += 1;
            }
            assert_eq!(at, number(record, "size"));
            assert_eq!(
                tree::root(&frontier) == b(record, "root"),
                s(record, "expect") == "ok"
            );
        }
        "opening" => assert_eq!(
            opening(&b(record, "identity_seed"), s(record, "handle")),
            Some(b(record, "opening"))
        ),
        kind => panic!("unexpected key log case {kind}"),
    }
}

fn check_vrf(record: &Value) {
    let alpha = unb64url(s(record, "alpha")).unwrap();
    match s(record, "name") {
        "flare_handle" => assert_eq!(alpha, leaf::handle_input("sam")),
        "flare_account" => assert_eq!(alpha, leaf::account_input(&[1; 32])),
        _ => {}
    }
    let proof = b(record, "proof");
    let public_key = b(record, "public_key");
    let verified = PublicKey::from_bytes(&public_key).and_then(|key| key.verify(&alpha, &proof));
    if s(record, "expect") == "refused" {
        assert!(verified.is_none());
        return;
    }
    let output = b(record, "output");
    assert_eq!(verified, Some(output));
    let secret = SecretKey::from_seed(&b(record, "secret_key"));
    assert_eq!(secret.public().to_bytes(), public_key);
    assert_eq!(secret.prove(&alpha), Some((proof, output)));
    if record.get("slot").is_some() {
        assert_eq!(leaf::slot_of(&output), b(record, "slot"));
    }
}

macro_rules! vector_tests {
    ($suite:ident, $json:ident, $check:ident, [$($name:ident),+ $(,)?]) => {
        mod $suite {
            use super::*;
            $(#[test] fn $name() { $check(&case($json, stringify!($name))); })+
            #[test]
            fn all_named_records_have_a_test() {
                let records = cases($json);
                let names = [$(stringify!($name)),+];
                assert_eq!(records.len(), names.len());
                for name in names {
                    assert_eq!(records.iter().filter(|record| record["name"] == name).count(), 1, "{name}");
                }
            }
        }
    };
}

vector_tests!(
    key_log,
    KEY_LOG,
    check_log,
    [
        root_of_1,
        root_of_2,
        root_of_3,
        root_of_8,
        inclusion,
        inclusion_bent,
        consistency,
        consistency_forked,
        consistency_from_empty,
        consistency_same_size,
        head,
        leaf_key,
        leaf_account,
        leaf_binding,
        leaf_tombstone,
        leaf_tombstone_server,
        commitment,
        lookup,
        lookup_wrong_opening,
        frontier,
        frontier_bent,
        opening,
    ]
);
vector_tests!(
    vrf_vectors,
    VRF,
    check_vrf,
    [
        rfc9381_16,
        rfc9381_17,
        rfc9381_18,
        flare_handle,
        flare_account,
        proof_changed,
        s_not_reduced,
        small_order_identity,
        small_order_eight,
        gamma_not_canonical,
    ]
);
