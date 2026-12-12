//! The test side of a client of the key log (docs/guidelines/keys.md K5, K6;
//! decision 42): the opening an account's devices derive, a take and a
//! removal that carry it, the VRF key pinned from the log's first leaf, the
//! checks of a lookup and of an account's proof, and the frontier
//! arithmetic the owner's monitor (`monitor.rs`) and the vectors share.
//! Every check uses `flare_vrf` and `keylog::tree` as a client would, never
//! the server's store.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use ed25519_dalek::{Signature, VerifyingKey};
use flare_server::auth::tokens::unb64;
use flare_server::keylog::leaf::{Kind, Leaf, WIRE_LEN, account_input, handle_input, slot_of};
use flare_server::keylog::log::{append_tx, head_message};
use flare_server::keylog::tree::{self, Hash};
use flare_server::state::AppState;
use flare_server::store::SqliteStore;
use flare_vrf::PublicKey;
use hkdf::Hkdf;
use serde_json::{Value, json};
use sha2::Sha256;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::cells::cell_config;
use super::client::{TestClient, b64url};
use super::{TestCell, TestResponse};

/// What a store-level take's binding opens with.
pub const STORE_OPENING: [u8; 32] = [0x5a; 32];

/// The opening the devices of `client`'s account derive for `handle`
/// (`contracts/key_log.json`, case `opening`): HKDF-SHA256 with no salt
/// over the identity seed.
pub fn opening_for(client: &TestClient, handle: &str) -> [u8; 32] {
    let seed = client.identity.to_bytes();
    let info = [b"flare kt opening v2\0".as_slice(), handle.as_bytes()].concat();
    let mut opening = [0u8; 32];
    Hkdf::<Sha256>::new(None, &seed)
        .expand(&info, &mut opening)
        .unwrap();
    opening
}

/// The binding of `handle` to `key` with `STORE_OPENING`, proved with the
/// directory's key: what a take through the store appends.
pub fn binding_for(state: &AppState, handle: &str, key: [u8; 32]) -> Leaf {
    let (_, output) = state
        .vrf
        .as_ref()
        .unwrap()
        .prove(&handle_input(handle))
        .unwrap();
    Leaf::binding(slot_of(&output), STORE_OPENING, key)
}

/// The signed `PUT` of `handle` with the account's opening.
pub async fn take_handle(cell: &TestCell, client: &TestClient, handle: &str) -> TestResponse {
    let body = json!({"opening": b64url(&opening_for(client, handle))});
    let path = format!("/v1/handles/{handle}");
    client.signed(cell, Method::PUT, &path, Some(body)).await
}

/// The signed `DELETE` of `handle` with the account's opening.
pub async fn remove_handle(cell: &TestCell, client: &TestClient, handle: &str) -> TestResponse {
    let opening = b64url(&opening_for(client, handle));
    let path = format!("/v1/handles/{handle}?opening={opening}");
    client.signed(cell, Method::DELETE, &path, None).await
}

/// Appends `leaf` at the cell's time in a transaction of the test's own,
/// through a store of its own on the cell's database: what a dishonest
/// directory would do. Returns its index.
pub async fn append(cell: &TestCell, leaf: Leaf) -> u64 {
    let store = SqliteStore::open(&cell.state.config.db).unwrap();
    let now = cell.clock.unix();
    let appended = store.write(move |tx| append_tx(tx, &leaf, now)).await;
    appended.unwrap()
}

pub async fn get(cell: &TestCell, path: &str) -> TestResponse {
    let request = Request::get(path).header(header::HOST, &cell.host);
    cell.send(request.body(Body::empty()).unwrap()).await
}

/// The key `GET /v1/cell` lists for the server's directory.
pub async fn directory_key(cell: &TestCell) -> VerifyingKey {
    let info = get(cell, "/v1/cell").await.json();
    let listed = info["cells"].as_array().unwrap().iter();
    let mut listed = listed.filter(|entry| entry["host"] == info["directory"]);
    let key = listed
        .next()
        .map_or(&info["public_key"], |entry| &entry["public_key"]);
    VerifyingKey::from_bytes(&bytes(key)).unwrap()
}

pub fn bytes<const N: usize>(value: &Value) -> [u8; N] {
    unb64(value.as_str().unwrap()).unwrap().try_into().unwrap()
}

pub(super) fn try_bytes<const N: usize>(value: &Value) -> Option<[u8; N]> {
    unb64(value.as_str()?)?.try_into().ok()
}

fn hashes(value: &Value) -> Option<Vec<Hash>> {
    value.as_array()?.iter().map(try_bytes).collect()
}

/// The identity key of `client`'s account.
pub fn key(client: &TestClient) -> [u8; 32] {
    client.identity.verifying_key().to_bytes()
}

/// A leaf as a page carries it: what opens it is not there. `None` for a
/// kind other than 1 to 4.
pub fn from_wire(wire: &[u8; WIRE_LEN]) -> Option<Leaf> {
    Some(Leaf {
        kind: Kind::from_u8(wire[0])?,
        slot: wire[1..33].try_into().ok()?,
        commitment: wire[33..].try_into().ok()?,
        opening: None,
        identity_key: None,
    })
}

/// A tombstone the server makes on its own: it commits to 32 zero bytes,
/// so the owner tells it from its own. None is made today; a dishonest
/// directory's test makes one.
pub fn server_tombstone(slot: [u8; 32]) -> Leaf {
    Leaf {
        kind: Kind::Tombstone,
        slot,
        commitment: [0; 32],
        opening: None,
        identity_key: None,
    }
}

/// The roots of the complete subtrees of the first `start` of `leaves`,
/// largest first.
pub fn frontier_of(leaves: &[Hash], start: usize) -> Vec<Hash> {
    let mut offset = 0;
    let bits = (0..usize::BITS).rev().map(|level| 1usize << level);
    bits.filter(|width| start & width != 0)
        .map(|width| {
            offset += width;
            tree::root(&leaves[offset - width..offset])
        })
        .collect()
}

/// `leaves` merged into `frontier`, the frontier of `start`: the frontier
/// of `start` plus the leaves, or `None` when it is too short.
pub(super) fn merge(start: u64, mut frontier: Vec<Hash>, leaves: &[Hash]) -> Option<Vec<Hash>> {
    for (at, leaf) in (start..).zip(leaves) {
        let (mut hash, mut n) = (*leaf, at);
        while n & 1 == 1 {
            hash = tree::node(&frontier.pop()?, &hash);
            n >>= 1;
        }
        frontier.push(hash);
    }
    Some(frontier)
}

/// The root a frontier's roots fold to, from the right.
pub(super) fn root_of(frontier: &[Hash]) -> Hash {
    let mut roots = frontier.iter().rev();
    let last = roots.next().copied().unwrap_or_else(|| tree::root(&[]));
    roots.fold(last, |right, left| tree::node(left, &right))
}

/// The root of the log of `frontier`'s leaves and then `leaves`.
pub fn fold(start: u64, frontier: Vec<Hash>, leaves: &[Hash]) -> Hash {
    root_of(&merge(start, frontier, leaves).unwrap())
}

/// The size, root and `as_of` of `head` when the directory's key signed it
/// and it names `vrf_key`.
pub fn verify_head(
    head: &Value,
    cell_key: &VerifyingKey,
    vrf_key: Option<&PublicKey>,
) -> Option<(u64, Hash, i64)> {
    let size = head["size"].as_u64()?;
    let root: Hash = try_bytes(&head["root"])?;
    let as_of = OffsetDateTime::parse(head["as_of"].as_str()?, &Rfc3339).ok()?;
    let as_of = as_of.unix_timestamp();
    let signature = Signature::from_bytes(&try_bytes(&head["signature"])?);
    let message = head_message(size, &root, u64::try_from(as_of).ok()?);
    cell_key.verify_strict(&message, &signature).ok()?;
    let named: [u8; 32] = try_bytes(&head["vrf_key"])?;
    vrf_key
        .is_none_or(|pinned| pinned.to_bytes() == named)
        .then_some((size, root, as_of))
}

/// The client's pin: the log's first leaf, of kind 4, from a page, and the
/// proof that the log of that one leaf is a prefix of a signed head.
pub async fn pin_vrf_key(cell: &TestCell, cell_key: &VerifyingKey) -> PublicKey {
    let page = get(cell, "/v1/key-log/leaves?start=0&count=1").await;
    assert_eq!(page.status, StatusCode::OK);
    let page = page.json();
    let first = from_wire(&bytes(&page["leaves"][0])).unwrap();
    assert_eq!((first.kind, first.slot), (Kind::Key, [0; 32]));
    let vrf_key = PublicKey::from_bytes(&first.commitment).unwrap();
    verify_head(&page["head"], cell_key, Some(&vrf_key)).unwrap();
    let head = get(cell, "/v1/key-log/head?from=1").await.json();
    let (size, root, _) = verify_head(&head, cell_key, Some(&vrf_key)).unwrap();
    let proof = hashes(&head["consistency"]).unwrap();
    assert!(tree::verify_consistency(
        1,
        size,
        &first.hash(),
        &root,
        &proof
    ));
    vrf_key
}

/// A proof of the leaf `make` rebuilds from the slot `input` proves, the
/// opening and `identity_key`, under a head the directory signed.
fn verify_proof(
    proof: &Value,
    input: &[u8],
    make: fn([u8; 32], [u8; 32], [u8; 32]) -> Leaf,
    identity_key: [u8; 32],
    cell_key: &VerifyingKey,
    vrf_key: &PublicKey,
) -> Option<()> {
    let (size, root, _) = verify_head(&proof["head"], cell_key, Some(vrf_key))?;
    let output = vrf_key.verify(input, &try_bytes(&proof["vrf_proof"])?)?;
    let leaf = make(
        slot_of(&output),
        try_bytes(&proof["opening"])?,
        identity_key,
    );
    let path = hashes(&proof["inclusion"])?;
    let index = proof["index"].as_u64()?;
    tree::verify_inclusion(index, size, &leaf.hash(), &path, &root).then_some(())
}

/// A lookup's answer for the handle `asked` checked end to end: the VRF
/// input is the handle asked for, never the answer's own `handle`, and an
/// answer that names another is refused.
pub fn verify_lookup(
    record: &Value,
    asked: &str,
    cell_key: &VerifyingKey,
    vrf_key: &PublicKey,
) -> bool {
    let checked = || {
        if record["handle"].as_str()? != asked {
            return None;
        }
        let input = handle_input(asked);
        let key = try_bytes(&record["identity_key"])?;
        let proof = &record["log_proof"];
        verify_proof(proof, &input, Leaf::binding, key, cell_key, vrf_key)
    };
    checked().is_some()
}

/// An account's proof checked end to end.
pub fn verify_account(
    proof: &Value,
    identity_key: [u8; 32],
    cell_key: &VerifyingKey,
    vrf_key: &PublicKey,
) -> bool {
    let input = account_input(&identity_key);
    verify_proof(
        proof,
        &input,
        Leaf::account,
        identity_key,
        cell_key,
        vrf_key,
    )
    .is_some()
}

/// The slot a take answered, when its proof verifies under `vrf_key`.
pub fn taken_slot(taken: &Value, handle: &str, vrf_key: &PublicKey) -> Option<[u8; 32]> {
    let output = vrf_key.verify(&handle_input(handle), &try_bytes(&taken["vrf_proof"])?)?;
    let slot = slot_of(&output);
    (try_bytes(&taken["slot"])? == slot).then_some(slot)
}

/// `cell` opened again on its own files, with its database's leaves
/// deleted first when `drop_leaves`: the state migration 0021 leaves.
pub fn reopen_cell(cell: &mut TestCell, drop_leaves: bool) {
    if drop_leaves {
        let conn = rusqlite::Connection::open(&cell.state.config.db).unwrap();
        let sql = "DELETE FROM log_leaves; DELETE FROM log_nodes; UPDATE handles SET slot = NULL";
        conn.execute_batch(sql).unwrap();
    }
    let dir = cell.state.config.db.parent().unwrap().to_owned();
    let opened = AppState::open(cell_config(&dir, &[]), cell.clock.clone());
    let mut state = opened.unwrap();
    state.limiter = std::sync::Arc::clone(&cell.state.limiter);
    cell.state = state;
    cell.reopen();
}
