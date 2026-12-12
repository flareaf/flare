//! Handles and requests to connect (docs/guidelines/keys.md K5, K6, K7;
//! docs/guidelines/delivery.md D4, D5, D10; docs/guidelines/cells.md C7):
//! an account takes, changes and frees one handle that the key log vouches
//! for, with the opening it chose; anyone looks one up as the log's head
//! has it, with the VRF proof and the opening that tie its leaf to it; and
//! a person's device leaves a sealed request of one size in the mailboxes
//! of the account behind a handle, on whichever cell that account lives.
//! What a request answers, and the work before its enqueue, never depend
//! on whether the handle exists. The service never derives an opening.

use axum::extract::Request;

use crate::api::delivery::contact::ConnectRequest;
use crate::api::delivery::keys::{HandleRecord, HandleTaken};
use crate::auth::extract::{Asker, Device};
use crate::auth::tokens::{b64, unb64};
use crate::cells::directory::lookup_handle;
use crate::cells::forward;
use crate::error::{ApiError, ApiResult};
use crate::keylog::leaf::{Kind, Leaf, handle_input, slot_of};
use crate::keylog::log::{proof_of, settled, vrf};
use crate::ratelimit::Class;
use crate::refusal;
use crate::service::mailbox::{arrived, uninterrupted};
use crate::state::AppState;
use crate::store::StoreError;
use crate::store::handles::Removed;

/// The one size of a request's sealed bytes (D10).
pub const SEALED_REQUEST_BYTES: usize = 512;

/// Handles nobody takes: names a stranger's request could pass off as the
/// service speaking (K7).
const RESERVED: &[&str] = &[
    "abuse", "admin", "flare", "flareaf", "help", "official", "root", "security", "staff",
    "support", "system",
];

/// 3 to 32 of `a-z`, `0-9` and `_`, as given: an uppercase letter is not
/// folded.
pub fn valid(handle: &str) -> bool {
    (3..=32).contains(&handle.len())
        && handle
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// The key the log's head binds `handle` to, from the newest leaf at the
/// handle's slot, with the proof, and when `from` is given, the proof that
/// the head extends the log of that size. A tombstone there, or no leaf,
/// is 404.
pub async fn lookup(app: &AppState, handle: String, from: Option<u64>) -> ApiResult<HandleRecord> {
    let nobody = ApiError::NotFound(refusal::NO_SUCH_HANDLE);
    if !valid(&handle) {
        return Err(nobody);
    }
    let (vrf_proof, output) = vrf(app)?.prove(&handle_input(&handle))?;
    let as_of = settled(app);
    let found = app.store.log_find(slot_of(&output), as_of, from).await?;
    // A purged account's binding has no opening any more: nobody's.
    let found = found.filter(|found| found.kind == Kind::Binding && found.opening.is_some());
    let found = found.ok_or(nobody)?;
    let identity_key = found
        .identity_key
        .ok_or(ApiError::Internal("binding key"))?;
    let log_proof = proof_of(app, &found, as_of, &vrf_proof)?;
    // An account with no `homes` row is this cell's own: one made before
    // homes were kept, on a cell that has not yet adopted it.
    let home = app.store.home_get(identity_key).await?;
    Ok(HandleRecord {
        handle,
        identity_key: b64(&identity_key),
        home: home.unwrap_or_else(|| app.config.cell_host.clone()),
        log_proof,
    })
}

/// Charges the account for one change of its handle: each is a leaf the
/// log keeps for ever.
fn charge(app: &AppState, device: &Device) -> ApiResult<()> {
    let account = b64(&device.identity_key);
    app.limiter
        .check(Class::HandleChange, &account, app.clock.now())
}

/// Makes `handle` the caller's account's with the binding `opening` opens,
/// freeing the one it held, and answers the handle's slot and its proof.
pub async fn take(
    app: &AppState,
    device: &Device,
    handle: String,
    opening: [u8; 32],
) -> ApiResult<HandleTaken> {
    device.person()?;
    if !valid(&handle) || RESERVED.contains(&handle.as_str()) {
        return Err(ApiError::Unprocessable(refusal::HANDLE_INVALID));
    }
    charge(app, device)?;
    let (vrf_proof, output) = vrf(app)?.prove(&handle_input(&handle))?;
    let slot = slot_of(&output);
    let leaf = Leaf::binding(slot, opening, device.identity_key);
    let now = app.clock.unix();
    let taken = app
        .store
        .handle_take(handle, device.identity_key, leaf, now)
        .await;
    taken.map_err(|error| match error {
        StoreError::Conflict => ApiError::Conflict(refusal::HANDLE_TAKEN),
        other => other.into(),
    })?;
    Ok(HandleTaken {
        slot: b64(&slot),
        vrf_proof: b64(&vrf_proof),
    })
}

/// Frees `handle` if the caller's account holds it and `opening` is its
/// binding's; nothing for a handle the account does not hold.
pub async fn remove(
    app: &AppState,
    device: &Device,
    handle: String,
    opening: [u8; 32],
) -> ApiResult<()> {
    device.person()?;
    charge(app, device)?;
    if !valid(&handle) {
        return Ok(());
    }
    let now = app.clock.unix();
    let removed = app
        .store
        .handle_remove(handle, device.identity_key, opening, now);
    match removed.await? {
        Removed::Freed | Removed::NotHeld => Ok(()),
        Removed::WrongOpening => Err(ApiError::Unprocessable(refusal::OPENING)),
    }
}

/// Queues a sealed request for the account behind `asked.handle`. The
/// limits and the size are checked first, for a handle that exists and one
/// that does not alike: by the asker's account, or for a request a peer
/// forwarded by that peer, then by its `network`. The handle is resolved by
/// the directory, from its settled head (K6). An account on another cell is
/// sent `original`, the request as it came, with no statement of the
/// device (D9); one a peer forwarded here is never sent on.
pub async fn request(
    app: &AppState,
    asker: &Asker,
    network: &str,
    asked: ConnectRequest,
    original: Request,
) -> ApiResult<()> {
    let now = app.clock.now();
    match asker {
        Asker::Device(device) => {
            let account = b64(&device.identity_key);
            app.limiter.check(Class::ConnectRequest, &account, now)?;
        }
        // The forwarding cell charged the account: here it has one budget
        // for all its people, whatever network it states (C7).
        Asker::Peer(by) => {
            app.limiter.check(Class::CellConnectRequest, by, now)?;
        }
    }
    app.limiter
        .check(Class::ConnectRequestNetwork, network, now)?;
    let sealed = unb64(&asked.sealed)
        .filter(|bytes| bytes.len() == SEALED_REQUEST_BYTES)
        .ok_or(ApiError::Unprocessable(refusal::SEALED_WRONG_SIZE))?;
    let Some((identity_key, home)) = lookup_handle(app, asked.handle, network).await? else {
        return Ok(());
    };
    if !home.eq_ignore_ascii_case(&app.config.cell_host) {
        if matches!(asker, Asker::Peer(_)) {
            tracing::warn!(code = "forward_loop", "request not sent on");
        } else if app.peers.get(&home).is_some() {
            // Whatever the home answers, the asker is told 202 (D10).
            let _ = forward::proxy(app, &home, original).await;
        }
        return Ok(());
    }
    // The write and its wakes are one piece: a caller that hangs up must
    // not leave a request queued and its readers asleep (D5).
    let app = app.clone();
    uninterrupted(async move {
        let now = app.clock.unix();
        for id in app.store.request_enqueue(identity_key, sealed, now).await? {
            arrived(&app, id);
        }
        Ok(())
    })
    .await
}
