//! The key log's formats against `contracts/key_log.json`
//! (docs/guidelines/keys.md K5, K6; RFC 9381; RFC 5869): v2 leaves, their
//! commitments and wire form, node hashes, inclusion and consistency
//! proofs, a page's frontier, a lookup checked end to end, the opening a
//! device derives and the signed head, as clients check them without a
//! server. With `FLARE_WRITE_VECTORS=1`, `key_log_vectors_are_current`
//! writes the file; without it the file must hold what this one makes.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::path::PathBuf;

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use flare_server::auth::tokens::{b64, unb64};
use flare_server::keylog::leaf::{self, Kind, Leaf, account_input, handle_input, slot_of};
use flare_server::keylog::log;
use flare_server::keylog::tree::{self, Hash};
use flare_vrf::{PublicKey, SecretKey};
use hkdf::Hkdf;
use serde_json::{Value, json};
use sha2::Sha256;
use support::keylog::{fold, frontier_of, server_tombstone};

const FILE: &str = "key_log.json";

const KEY_LOG_FORMAT: &str = "The key-transparency log, version 2 (docs/guidelines/keys.md K5, K6): an RFC 6962 Merkle \
tree whose leaves name no handle and no key. A leaf's data (83 bytes) is the 18 bytes \"flare log leaf v2\" and a zero byte, \
its kind (1 account, 2 handle binding, 3 tombstone, 4 the directory's VRF key), its slot (32 bytes) and its commitment (32 \
bytes); on the wire (a page of GET /v1/key-log/leaves) a leaf is the 65 bytes after the label. A leaf's slot is the first 32 \
bytes of the VRF output (contracts/vrf.json) of its name: for a handle, \"flare kt handle v2\" and a zero byte then the \
handle's UTF-8 bytes; for an account, \"flare kt account v2\" and a zero byte then the 32-byte identity key. A leaf's index \
is its position in the log, from 0, and is no part of the leaf. A binding's or an account's commitment is SHA-256 of \"flare \
kt commitment v2\" and a zero byte, the 32-byte opening and the identity key; the tombstone an account asks for commits the \
same way with \"flare kt tombstone v2\" and a zero byte and the binding's opening; a tombstone the server makes on its own \
commits to 32 zero bytes. The key leaf, the log's first, has a slot of 32 zero bytes and the VRF public key as its \
commitment. A binding's opening is derived on the account's devices: HKDF-SHA256 (RFC 5869) with no salt, the 32-byte \
identity seed as the input keying material, info \"flare kt opening v2\" and a zero byte then the handle's UTF-8 bytes, 32 \
bytes of output. A leaf hash is SHA-256 of a 0x00 byte followed by the leaf data; a node hash is SHA-256 of a 0x01 byte, the \
left hash and the right hash. A tree of n > 1 leaves splits at k, the largest power of two below n; the root of one leaf is \
its leaf hash and the root of an empty log is SHA-256 of nothing. An inclusion proof is RFC 6962 §2.1.1's audit path, from \
the leaf's sibling up to the root; a consistency proof is §2.1.2's list between two sizes, in the RFC's order; RFC 9162 \
§2.1.3.2 and §2.1.4.2 give the checks. From size 0, or to the same size, the proof is empty and the roots decide. A \
leaf's hash is over its wire bytes as served, after the label; a leaf of a kind other than 1 to 4 at the client's own slot \
is a leaf it did not make, and elsewhere it is only hashed. A frontier is the roots of the complete subtrees of the first \
start leaves, largest first (one per set bit of start): merging a page's leaf hashes in on the right and folding the roots \
from the right gives the root of start plus the leaves. A client merges a page's leaves into the frontier it kept for \
start, the one of the size it last verified. The frontier a page serves is only for a client that holds a verified head of \
size start and no frontier: it takes it only when folding it gives that head's root, and for start 0 it is empty; a \
served frontier alone proves nothing about the first start leaves. A lookup gives the handle, the identity key, the VRF \
proof and the opening, and the index, size, path and root. The VRF input of a lookup is built from the handle the client \
asked for, never from a field of the answer, and an answer whose handle differs is refused: the VRF proof's output for \
that input gives the slot, which with the opening and the key rebuilds the binding, which the path must take to the \
root. An owner's own slot comes from its own take's proof, or from a lookup verified with its own handle. A lookup case shows that the leaf is in the log under the head, not that it is the newest: the leaf at position 5 of \
this log ends sam's binding, and a server would answer 404 at this size. A head is signed with Ed25519 by the directory \
cell's key over the 18 bytes \"flare log head v1\" and a zero byte, the size as a big-endian u64, the root, then as_of as a \
big-endian u64 of Unix seconds; message is those bytes. The leaves here: position 0 the key leaf of the VRF test key (seed \
32 bytes of 0x09), positions 1 to 7 accounts of keys of 32 bytes of i with openings of 32 bytes of 0x20 + i, except \
position 3, a binding of sam to 32 bytes of 3 with an opening of 32 bytes of 0x33, and position 5, its tombstone. Every \
hash, leaf, key, proof and signature is base64url without padding. expect is ok or refused. The head's key is a test key: \
the Ed25519 seed of 32 bytes of 0x07.";

/// The time the head case describes.
const AS_OF: u64 = 1_800_000_000;

fn vrf() -> SecretKey {
    SecretKey::from_seed(&[0x09; 32])
}

fn slot(input: &[u8]) -> [u8; 32] {
    slot_of(&vrf().prove(input).unwrap().1)
}

/// The eight leaves the format describes.
fn log_leaves() -> Vec<Leaf> {
    let sam = slot(&handle_input("sam"));
    (0..8u8)
        .map(|i| match i {
            0 => Leaf::key(&vrf().public().to_bytes()),
            3 => Leaf::binding(sam, [0x33; 32], [3; 32]),
            5 => Leaf::tombstone(sam, [0x33; 32], [3; 32]),
            _ => Leaf::account(slot(&account_input(&[i; 32])), [0x20 + i; 32], [i; 32]),
        })
        .collect()
}

fn texts<T: AsRef<[u8]>>(items: &[T]) -> Vec<String> {
    items.iter().map(|item| b64(item.as_ref())).collect()
}

fn leaf_case(name: &str, leaf: &Leaf) -> Value {
    let mut case = json!({"name": name, "kind": "leaf", "leaf_kind": leaf.kind as u8, "slot": b64(&leaf.slot),
        "commitment": b64(&leaf.commitment), "data": b64(&leaf.data()), "wire": b64(&leaf.wire()), "hash": b64(&leaf.hash())});
    if let (Some(opening), Some(key)) = (leaf.opening, leaf.identity_key) {
        case["opening"] = json!(b64(&opening));
        case["identity_key"] = json!(b64(&key));
    }
    case
}

fn key_log_vectors() -> Value {
    let all = log_leaves();
    let datas: Vec<[u8; 83]> = all.iter().map(Leaf::data).collect();
    let leaves: Vec<Hash> = all.iter().map(Leaf::hash).collect();
    let root8 = tree::root(&leaves);
    let mut cases = Vec::new();
    for n in [1usize, 2, 3, 8] {
        let root = tree::root(&leaves[..n]);
        cases.push(json!({"name": format!("root_of_{n}"), "kind": "root", "leaves": texts(&datas[..n]), "root": b64(&root)}));
    }
    let path = tree::inclusion(2, &leaves).unwrap();
    let mut bent = path.clone();
    bent[0][0] ^= 1;
    for (name, path, expect) in [
        ("inclusion", &path, "ok"),
        ("inclusion_bent", &bent, "refused"),
    ] {
        cases.push(json!({"name": name, "kind": "inclusion", "index": 2, "size": 8, "leaf": b64(&datas[2]), "path": texts(path), "root": b64(&root8), "expect": expect}));
    }
    let proof = tree::consistency(3, &leaves).unwrap();
    let mut forked = leaves[..3].to_vec();
    forked[0] = Leaf::key(&[0xff; 32]).hash();
    for (name, first_root, expect) in [
        ("consistency", tree::root(&leaves[..3]), "ok"),
        ("consistency_forked", tree::root(&forked), "refused"),
    ] {
        cases.push(json!({"name": name, "kind": "consistency", "first": 3, "second": 8, "first_root": b64(&first_root), "second_root": b64(&root8), "proof": texts(&proof), "expect": expect}));
    }
    let empty: Vec<Hash> = Vec::new();
    for (name, first, first_root) in [
        ("consistency_from_empty", 0, tree::root(&[])),
        ("consistency_same_size", 8, root8),
    ] {
        cases.push(json!({"name": name, "kind": "consistency", "first": first, "second": 8, "first_root": b64(&first_root), "second_root": b64(&root8), "proof": texts(&empty), "expect": "ok"}));
    }
    let key = SigningKey::from_bytes(&[0x07; 32]);
    let message = log::head_message(8, &root8, AS_OF);
    let signature = key.sign(&message);
    cases.push(json!({"name": "head", "kind": "head", "size": 8, "root": b64(&root8), "as_of": AS_OF, "public_key": b64(key.verifying_key().as_bytes()), "message": b64(&message), "signature": b64(&signature.to_bytes()), "expect": "ok"}));
    for (name, at) in [
        ("leaf_key", 0),
        ("leaf_account", 1),
        ("leaf_binding", 3),
        ("leaf_tombstone", 5),
    ] {
        cases.push(leaf_case(name, &all[at]));
    }
    cases.push(leaf_case(
        "leaf_tombstone_server",
        &server_tombstone(all[3].slot),
    ));
    let (opening, identity_key) = ([0x33; 32], [3; 32]);
    cases.push(json!({"name": "commitment", "kind": "commitment", "opening": b64(&opening), "identity_key": b64(&identity_key),
        "commitment": b64(&leaf::commitment(&opening, &identity_key)), "tombstone": b64(&leaf::tombstone_commitment(&opening, &identity_key))}));
    let (vrf_proof, _) = vrf().prove(&handle_input("sam")).unwrap();
    let path = tree::inclusion(3, &leaves).unwrap();
    for (name, opening, expect) in [
        ("lookup", [0x33; 32], "ok"),
        ("lookup_wrong_opening", [0x34; 32], "refused"),
    ] {
        cases.push(json!({"name": name, "kind": "lookup", "handle": "sam", "identity_key": b64(&identity_key), "vrf_key": b64(&vrf().public().to_bytes()),
            "vrf_proof": b64(&vrf_proof), "opening": b64(&opening), "index": 3, "size": 8, "path": texts(&path), "root": b64(&root8), "expect": expect}));
    }
    let frontier = frontier_of(&leaves, 3);
    let mut bent = frontier.clone();
    bent[0][0] ^= 1;
    let wires: Vec<[u8; 65]> = all[3..].iter().map(Leaf::wire).collect();
    for (name, frontier, expect) in [
        ("frontier", &frontier, "ok"),
        ("frontier_bent", &bent, "refused"),
    ] {
        cases.push(json!({"name": name, "kind": "frontier", "start": 3, "frontier": texts(frontier), "leaves": texts(&wires), "size": 8, "root": b64(&root8), "expect": expect}));
    }
    let info = [b"flare kt opening v2\0".as_slice(), b"sam"].concat();
    let mut derived = [0u8; 32];
    Hkdf::<Sha256>::new(None, &[0x05; 32])
        .expand(&info, &mut derived)
        .unwrap();
    cases.push(json!({"name": "opening", "kind": "opening", "identity_seed": b64(&[0x05; 32]), "handle": "sam", "opening": b64(&derived)}));
    json!({"format": KEY_LOG_FORMAT, "cases": cases})
}

fn contract() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../contracts")
        .join(FILE)
}

fn bytes(value: &Value) -> Vec<u8> {
    unb64(value.as_str().unwrap()).unwrap()
}

fn array<const N: usize>(value: &Value) -> [u8; N] {
    bytes(value).try_into().unwrap()
}

fn hash_list(value: &Value) -> Vec<Hash> {
    value.as_array().unwrap().iter().map(array).collect()
}

fn number(value: &Value) -> u64 {
    value.as_u64().unwrap()
}

#[test]
fn key_log_vectors_are_current() {
    let made = key_log_vectors();
    if std::env::var_os("FLARE_WRITE_VECTORS").is_some() {
        let mut text = serde_json::to_string_pretty(&made).unwrap();
        text.push('\n');
        std::fs::write(contract(), text).unwrap();
    }
    let kept: Value = serde_json::from_str(&std::fs::read_to_string(contract()).unwrap()).unwrap();
    assert_eq!(kept, made, "contracts/{FILE} is not what this test makes");
}

/// A leaf rebuilt from its kind, slot and commitment, checked against what
/// opens it when the case gives that.
fn leaf_holds(case: &Value) {
    let kind = Kind::from_u8(u8::try_from(number(&case["leaf_kind"])).unwrap()).unwrap();
    let (slot, commitment) = (array(&case["slot"]), array(&case["commitment"]));
    if let (Some(opening), Some(key)) = (case.get("opening"), case.get("identity_key")) {
        let (opening, key) = (array(opening), array(key));
        let made = match kind {
            Kind::Account => Leaf::account(slot, opening, key),
            Kind::Binding => Leaf::binding(slot, opening, key),
            _ => Leaf::tombstone(slot, opening, key),
        };
        assert_eq!(made.commitment, commitment);
    }
    let leaf = Leaf {
        kind,
        slot,
        commitment,
        opening: None,
        identity_key: None,
    };
    assert_eq!(leaf.data().to_vec(), bytes(&case["data"]));
    assert_eq!(leaf.wire().to_vec(), bytes(&case["wire"]));
    assert_eq!(leaf.hash(), array(&case["hash"]));
}

#[test]
fn key_log_vectors_hold() {
    let kept: Value = serde_json::from_str(&std::fs::read_to_string(contract()).unwrap()).unwrap();
    let cases = kept["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 22);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let held = match case["kind"].as_str().unwrap() {
            "root" => {
                let datas = case["leaves"].as_array().unwrap().iter().map(bytes);
                let leaves: Vec<Hash> = datas.map(|data| tree::leaf_hash(&data)).collect();
                assert_eq!(tree::root(&leaves), array(&case["root"]), "{name}");
                continue;
            }
            "leaf" => {
                leaf_holds(case);
                continue;
            }
            "commitment" => {
                let (opening, key) = (array(&case["opening"]), array(&case["identity_key"]));
                assert_eq!(leaf::commitment(&opening, &key), array(&case["commitment"]));
                assert_eq!(
                    leaf::tombstone_commitment(&opening, &key),
                    array(&case["tombstone"])
                );
                continue;
            }
            "opening" => {
                let info = [
                    b"flare kt opening v2\0".as_slice(),
                    case["handle"].as_str().unwrap().as_bytes(),
                ]
                .concat();
                let mut derived = [0u8; 32];
                let seed: [u8; 32] = array(&case["identity_seed"]);
                Hkdf::<Sha256>::new(None, &seed)
                    .expand(&info, &mut derived)
                    .unwrap();
                assert_eq!(derived, array(&case["opening"]), "{name}");
                continue;
            }
            "inclusion" => {
                let leaf = tree::leaf_hash(&bytes(&case["leaf"]));
                let (index, size) = (number(&case["index"]), number(&case["size"]));
                let path = hash_list(&case["path"]);
                tree::verify_inclusion(index, size, &leaf, &path, &array(&case["root"]))
            }
            "consistency" => {
                let (first, second) = (number(&case["first"]), number(&case["second"]));
                let (old, new) = (array(&case["first_root"]), array(&case["second_root"]));
                tree::verify_consistency(first, second, &old, &new, &hash_list(&case["proof"]))
            }
            "lookup" => {
                let vrf_key = PublicKey::from_bytes(&array(&case["vrf_key"])).unwrap();
                let input = handle_input(case["handle"].as_str().unwrap());
                let output = vrf_key.verify(&input, &array(&case["vrf_proof"])).unwrap();
                let leaf = Leaf::binding(
                    slot_of(&output),
                    array(&case["opening"]),
                    array(&case["identity_key"]),
                );
                let (index, size) = (number(&case["index"]), number(&case["size"]));
                let path = hash_list(&case["path"]);
                tree::verify_inclusion(index, size, &leaf.hash(), &path, &array(&case["root"]))
            }
            "frontier" => {
                let wires = case["leaves"].as_array().unwrap().iter();
                let leaves: Vec<Hash> = wires
                    .map(|wire| tree::leaf_hash(&[leaf::LEAF_LABEL, &bytes(wire)].concat()))
                    .collect();
                let frontier = hash_list(&case["frontier"]);
                let start = number(&case["start"]);
                assert_eq!(start + leaves.len() as u64, number(&case["size"]), "{name}");
                fold(start, frontier, &leaves) == array::<32>(&case["root"])
            }
            "head" => {
                let (size, as_of) = (number(&case["size"]), number(&case["as_of"]));
                let message = log::head_message(size, &array(&case["root"]), as_of);
                assert_eq!(message, bytes(&case["message"]), "{name}");
                let key = VerifyingKey::from_bytes(&array(&case["public_key"])).unwrap();
                let signature = Signature::from_bytes(&array(&case["signature"]));
                key.verify_strict(&message, &signature).is_ok()
            }
            other => panic!("{name}: kind {other}"),
        };
        let expected = case["expect"].as_str().unwrap() == "ok";
        assert_eq!(held, expected, "{name}");
    }
}
