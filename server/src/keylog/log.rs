//! The key log as the cell keeps it (docs/guidelines/keys.md K5, K6;
//! ARCHITECTURE.md D11, D16): leaves appended in the transaction that makes
//! what they record, and heads signed by the cell key. A head covers the
//! leaves appended `SETTLE_SECS` before it is asked for, so a cell restored
//! from its copy never signs a log that lacks a leaf it once covered; a
//! head and its proofs come from one read, so they always agree.

use rusqlite::Transaction;

use super::leaf::{Kind, Leaf, account_input, slot_of};
use super::tree::Hash;
use super::vrf_key::VrfKey;
use crate::api::delivery::key_log::{LogHead, LogProof};
use crate::api::wire::rfc3339;
use crate::auth::tokens::{b64, random};
use crate::error::{ApiError, ApiResult};
use crate::refusal;
use crate::state::AppState;
use crate::store::StoreResult;
use crate::store::keylog::{Found, log_append_tx};

const HEAD_LABEL: &[u8] = b"flare log head v1\0";

/// How old a leaf is before a head covers it: well past the second the
/// database's copy may lag behind (D16).
pub const SETTLE_SECS: i64 = 10;

/// What a head's signature covers: the label, the size as a big-endian
/// u64, the root, then the time the head describes as big-endian u64 Unix
/// seconds.
pub fn head_message(size: u64, root: &Hash, as_of: u64) -> Vec<u8> {
    let mut message = Vec::with_capacity(HEAD_LABEL.len() + 8 + root.len() + 8);
    message.extend_from_slice(HEAD_LABEL);
    message.extend_from_slice(&size.to_be_bytes());
    message.extend_from_slice(root);
    message.extend_from_slice(&as_of.to_be_bytes());
    message
}

/// Appends `leaf` in the caller's transaction and returns its index. The
/// server appends only in the transaction of what a leaf records; a test
/// calls it to append what a dishonest directory would.
pub fn append_tx(tx: &Transaction<'_>, leaf: &Leaf, now: i64) -> StoreResult<u64> {
    log_append_tx(tx, leaf, now)
}

/// The directory's VRF key: only the directory holds one.
pub(crate) fn vrf(app: &AppState) -> ApiResult<&VrfKey> {
    app.vrf
        .as_deref()
        .ok_or(ApiError::Forbidden(refusal::NOT_THE_DIRECTORY))
}

/// The leaf of a new account: its slot proved now, its opening drawn by
/// the directory.
pub(crate) fn account_leaf(app: &AppState, identity_key: [u8; 32]) -> ApiResult<Leaf> {
    let (_, output) = vrf(app)?.prove(&account_input(&identity_key))?;
    Ok(Leaf::account(slot_of(&output), random(), identity_key))
}

/// The time a head asked for now describes: it covers every leaf appended
/// at or before it.
pub(crate) fn settled(app: &AppState) -> i64 {
    app.clock.unix() - SETTLE_SECS
}

/// Base64url texts of `hashes`.
pub(crate) fn texts(hashes: &[Hash]) -> Vec<String> {
    hashes.iter().map(|hash| b64(hash)).collect()
}

/// The head of the log of `size` leaves with `root` as of `as_of`, signed
/// by the cell key, naming the VRF key and carrying `consistency`.
pub(crate) fn signed(
    app: &AppState,
    size: u64,
    root: &Hash,
    as_of: i64,
    consistency: &[Hash],
) -> ApiResult<LogHead> {
    let vrf_key = b64(&vrf(app)?.public());
    let seconds = u64::try_from(as_of).map_err(|_| ApiError::Internal("log time"))?;
    let signature = app.cell_key.sign(&head_message(size, root, seconds));
    Ok(LogHead {
        size,
        root: b64(root),
        as_of: rfc3339(as_of)?,
        signature: b64(&signature),
        consistency: texts(consistency),
        vrf_key,
    })
}

/// The signed head, and when `from` is given, the proof that it extends the
/// log of that size.
pub async fn head(app: &AppState, from: Option<u64>) -> ApiResult<LogHead> {
    let as_of = settled(app);
    let view = app.store.log_view(as_of, from).await?;
    let consistency = view
        .consistency
        .ok_or(ApiError::Unprocessable(refusal::FROM_AHEAD_OF_LOG))?;
    signed(app, view.size, &view.root, as_of, &consistency)
}

/// The proof of the leaf `found`, whose name `vrf_proof` proves, under the
/// head of its view as of `as_of`.
pub(crate) fn proof_of(
    app: &AppState,
    found: &Found,
    as_of: i64,
    vrf_proof: &[u8],
) -> ApiResult<LogProof> {
    let consistency = found.log.consistency.as_deref();
    let consistency = consistency.ok_or(ApiError::Unprocessable(refusal::FROM_AHEAD_OF_LOG))?;
    let opening = found.opening.ok_or(ApiError::Internal("leaf opening"))?;
    Ok(LogProof {
        head: signed(app, found.log.size, &found.log.root, as_of, consistency)?,
        index: found.index,
        inclusion: texts(&found.inclusion),
        vrf_proof: b64(vrf_proof),
        opening: b64(&opening),
    })
}

/// The proof that the settled log holds the account with `identity_key`,
/// and when `from` is given, that its head extends the log of that size;
/// none when the newest leaf at the account's slot is not an account leaf.
pub async fn account_proof(
    app: &AppState,
    identity_key: [u8; 32],
    from: Option<u64>,
) -> ApiResult<Option<LogProof>> {
    let (vrf_proof, output) = vrf(app)?.prove(&account_input(&identity_key))?;
    let as_of = settled(app);
    let found = app.store.log_find(slot_of(&output), as_of, from).await?;
    // A purged account's leaf keeps its hash and loses its opening: it is
    // proven for nobody (`store::purge`).
    let found = found.filter(|found| found.kind == Kind::Account && found.opening.is_some());
    found
        .map(|found| proof_of(app, &found, as_of, &vrf_proof))
        .transpose()
}
