//! Groups and their commits (docs/guidelines/delivery.md D5, D15, D16, D17,
//! D20, D21; ARCHITECTURE.md D14, §5): a device opens a group, and after
//! that the group's own token is what changes it. A commit is checked here
//! in everything the body says by itself, then written by the store in one
//! transaction, and its wakes follow the write as one piece of work. A
//! group nobody is left in is deleted by the sweeper.

use std::collections::HashSet;

use axum::http::HeaderMap;
use time::OffsetDateTime;

use crate::address::{Address, GroupId};
use crate::api::delivery::groups::{Commit, Group, NewGroup};
use crate::auth::extract::{Device, GroupToken, TokenEpoch};
use crate::auth::tokens::{b64, sha256, unb64};
use crate::cells::handoff;
use crate::error::{ApiError, ApiResult};
use crate::ratelimit::{self, Class};
use crate::refusal::{self, Refusal};
use crate::service::fanout::{SEND_ANSWER_KEPT, SEND_SCOPE};
use crate::service::mailbox::{arrived, uninterrupted};
use crate::state::AppState;
use crate::store::StoreError;
use crate::store::groups::{CommitInput, FirstMember, GroupCreation};
use crate::store::outbox::by_host;

/// The most key-package references one commit may name, over all its
/// welcomes and removals: what one upload of key packages takes. It bounds
/// what one commit writes while every other writer waits.
pub const MAX_WELCOMED: usize = 100;
/// The longest `Idempotency-Key`.
const MAX_KEY: usize = 128;
/// What a commit's answer is kept under, before the group's id.
const COMMIT_SCOPE: &str = "commit:";

/// The request's `Idempotency-Key`: there once, 1 to 128 visible ASCII
/// characters.
pub fn idempotency_key(headers: &HeaderMap) -> ApiResult<String> {
    let mut values = headers.get_all("idempotency-key").iter();
    let one = values.next().filter(|_| values.next().is_none());
    one.and_then(|value| value.to_str().ok())
        .filter(|key| !key.is_empty() && key.len() <= MAX_KEY)
        .filter(|key| key.bytes().all(|byte| byte.is_ascii_graphic()))
        .map(str::to_owned)
        .ok_or(ApiError::Unprocessable(refusal::IDEMPOTENCY_KEY))
}

/// A SHA-256 as a body carries it.
fn hash(text: &str) -> Option<[u8; 32]> {
    unb64(text)?.try_into().ok()
}

/// Whether `text` is a canonical reference on this cell: 32 bytes as
/// base64url without padding, at this cell's host.
fn is_member_ref(app: &AppState, text: &str) -> bool {
    let address: Result<Address, _> = text.parse();
    address.is_ok_and(|address| address.is_reference() && address.is_local(&app.config))
}

/// Where a reference a welcome names lives: `None` for this cell, the
/// peer's host as the peers file lists it for another cell of this server,
/// and 422 for any other host.
fn ref_cell(app: &AppState, text: &str) -> ApiResult<Option<String>> {
    let refuse = ApiError::Unprocessable(refusal::KEY_PACKAGE_REF);
    let address: Address = text.parse().map_err(|_| refuse)?;
    if address.is_local(&app.config) {
        return Ok(None);
    }
    let peer = app.peers.get(address.host()).ok_or(refuse)?;
    Ok(Some(peer.host.clone()))
}

/// Opens a group at epoch 0 with the caller's mailbox as its first member.
/// Nothing is queued, so nobody is woken.
pub async fn create(app: &AppState, caller: &Device, body: NewGroup) -> ApiResult<Group> {
    let token_hash = check_create(app, caller, &body)?;
    let group_id =
        GroupId::new(&app.config.cell_host).map_err(|_| ApiError::Internal("group id"))?;
    let created = app.store.group_create(
        group_id.clone(),
        token_hash,
        body.member_ref,
        caller.mailbox_id,
    );
    created.await.map_err(create_error)?;
    Ok(created_group(group_id.to_string()))
}

/// The retry-safe create path. The boolean says whether this request opened
/// the group; a replay returns the original answer even after a commit.
pub async fn create_once(
    app: &AppState,
    caller: Device,
    key: &str,
    body: NewGroup,
) -> ApiResult<(Group, bool)> {
    let token_hash = check_create(app, &caller, &body)?;
    let key = hash(key).ok_or(ApiError::Unprocessable(refusal::IDEMPOTENCY_KEY))?;
    // The id's home is this cell, as `create` makes it.
    let group = FirstMember {
        group_id: GroupId::new(&app.config.cell_host)
            .map_err(|_| ApiError::Internal("group id"))?,
        token_hash,
        member_ref: body.member_ref,
        mailbox_id: caller.mailbox_id,
    };
    let result = app
        .store
        .group_create_once(caller.device_id, key, group, app.clock.unix())
        .await
        .map_err(create_error)?;
    match result {
        GroupCreation::First(id) => Ok((created_group(id), true)),
        GroupCreation::Replay(id) => Ok((created_group(id), false)),
        GroupCreation::DifferentBody => Err(ApiError::Conflict(refusal::IDEMPOTENCY_KEY)),
    }
}

fn check_create(app: &AppState, caller: &Device, body: &NewGroup) -> ApiResult<[u8; 32]> {
    caller.person()?;
    // Opening groups has an account budget besides the device's.
    let account = b64(&caller.identity_key);
    app.limiter
        .check(Class::GroupCreate, &account, app.clock.now())?;
    let token_hash = hash(&body.delivery_token_hash)
        .ok_or(ApiError::Unprocessable(refusal::DELIVERY_TOKEN_HASH))?;
    if !is_member_ref(app, &body.member_ref) {
        return Err(ApiError::Unprocessable(refusal::MEMBER_REF));
    }
    Ok(token_hash)
}

fn create_error(error: StoreError) -> ApiError {
    match error {
        StoreError::Conflict => ApiError::Unprocessable(refusal::MEMBER_REF),
        other => other.into(),
    }
}

fn created_group(group_id: String) -> Group {
    Group { group_id, epoch: 0 }
}

/// Accepts a commit and returns its answer as it is stored: a status and a
/// body. A token one epoch old is the loser of a race, or a retry of the
/// commit that won: it gets the answer kept under its key, or 409 (D16).
/// The answer is kept under the key and the commit's digest, so another
/// commit sent under the same key is not told it won (D17).
pub async fn commit(
    app: &AppState,
    auth: GroupToken,
    key: String,
    body: Commit,
) -> ApiResult<(u16, Vec<u8>)> {
    let scope = format!("{COMMIT_SCOPE}{}", auth.group_id);
    let key = format!("{key}#{}", b64(&sha256(body.commit.as_bytes())));
    let moved_on = ApiError::Conflict(refusal::EPOCH_MOVED_ON);
    if auth.epoch == TokenEpoch::Previous {
        let kept = app.store.idempotency_get(scope, key).await?;
        return kept.ok_or(moved_on);
    }
    // With the current token, an epoch that is not the group's is a retry
    // of a commit that won, sent with the token it gave, or the client's
    // mistake, not a race: a 409 would send it to a mailbox with nothing
    // new in it.
    if body.epoch != auth.group_epoch {
        let kept = app.store.idempotency_get(scope, key).await?;
        return kept.ok_or(ApiError::Unprocessable(refusal::EPOCH));
    }
    let (input, welcomed) = checked(app, auth.group_id, scope, key, body)?;
    // Once its bytes are known, and not for a retry answered above: the
    // budget a group's sends and commits share (D20). A commit the store
    // then refuses has been written to every mailbox and rolled back, and
    // keeps what it was charged. Each welcome counts once, wherever its
    // devices are.
    let cost = ratelimit::kib(input.commit.len() + welcomed);
    let group = input.group_id.to_string();
    app.limiter
        .check_cost(Class::GroupBytes, &group, cost, app.clock.now())?;
    // The write and its wakes are one piece: a client that hangs up after
    // the commit is written must not leave the members' streams asleep on
    // what was queued (D5).
    let (app, now) = (app.clone(), app.clock.unix());
    uninterrupted(async move {
        let committed = app.store.group_commit(input, now).await;
        let committed = committed.map_err(|error| match error {
            StoreError::Conflict => moved_on,
            StoreError::NotFound => ApiError::Unprocessable(refusal::KEY_PACKAGE_REF),
            StoreError::Full => ApiError::Unprocessable(refusal::GROUP_FULL),
            // Deleted by the sweeper since the token was read: what any
            // group the cell does not have is answered.
            StoreError::Gone => ApiError::Unauthorized(refusal::DELIVERY_TOKEN),
            // Sent with the revocation by the sponsor's device: a member's
            // client adds the removal and commits again (agents.md A4).
            StoreError::Refused(reason) => ApiError::Conflict(reason),
            other => other.into(),
        })?;
        // A retry queued nothing, so it wakes nobody.
        for mailbox_id in committed.mailboxes {
            arrived(&app, mailbox_id);
        }
        handoff::kick(&app);
        Ok((committed.status, committed.body))
    })
    .await
}

/// Everything a commit's body says by itself, checked before the store is
/// asked anything: the encodings, the sizes, and the references a welcome
/// may name. A commit and each Welcome have the handshake limit, not a
/// message's (D21). A welcome's references on this cell stay in `welcomes`,
/// and those on a peer go to `handed`, once per peer. Returns the input and
/// the bytes of every welcome, each counted once.
fn checked(
    app: &AppState,
    group_id: GroupId,
    scope: String,
    key: String,
    body: Commit,
) -> ApiResult<(CommitInput, usize)> {
    let limit = app.config.max_handshake_bytes;
    let message = |text: &str, invalid: Refusal, too_large: Refusal| {
        let bytes = unb64(text).ok_or(ApiError::Unprocessable(invalid))?;
        if bytes.len() > limit {
            return Err(ApiError::TooLarge(too_large));
        }
        Ok(bytes)
    };
    let commit = message(
        &body.commit,
        refusal::COMMIT_INVALID,
        refusal::COMMIT_TOO_LARGE,
    )?;
    let next_token_hash = hash(&body.next_delivery_token_hash);
    let next_token_hash =
        next_token_hash.ok_or(ApiError::Unprocessable(refusal::NEXT_TOKEN_HASH))?;
    // Welcomed and removed together: one commit writes this many rows.
    let named = body.welcomes.iter().map(|one| one.key_package_refs.len());
    if named.sum::<usize>() + body.removed.len() > MAX_WELCOMED {
        return Err(ApiError::Unprocessable(refusal::TOO_MANY_KEY_PACKAGE_REFS));
    }
    // A welcomed one is of this server; every one is named once in the
    // whole commit. A removed one may be a member on another cell.
    let mut seen = HashSet::new();
    let mut once = |reference: &str| {
        if seen.insert(reference.to_owned()) {
            Ok(())
        } else {
            Err(ApiError::Unprocessable(refusal::KEY_PACKAGE_REF))
        }
    };
    let mut welcomes = Vec::with_capacity(body.welcomes.len());
    let mut handed = Vec::new();
    let mut welcomed = 0;
    for one in &body.welcomes {
        if one.key_package_refs.is_empty() {
            return Err(ApiError::Unprocessable(
                refusal::WELCOME_WITHOUT_KEY_PACKAGE_REF,
            ));
        }
        let (mut local, mut elsewhere) = (Vec::new(), Vec::new());
        for reference in &one.key_package_refs {
            once(reference)?;
            match ref_cell(app, reference)? {
                None => local.push(reference.clone()),
                Some(host) => elsewhere.push((reference.clone(), host)),
            }
        }
        let bytes = message(
            &one.welcome,
            refusal::WELCOME_INVALID,
            refusal::WELCOME_TOO_LARGE,
        )?;
        welcomed += bytes.len();
        for (host, refs) in by_host(elsewhere) {
            handed.push((host, refs, bytes.clone()));
        }
        if !local.is_empty() {
            welcomes.push((local, bytes));
        }
    }
    for reference in &body.removed {
        once(reference)?;
    }
    let input = CommitInput {
        group_id,
        epoch: body.epoch,
        commit,
        welcomes,
        handed,
        removed: body.removed,
        next_token_hash,
        scope,
        key,
    };
    Ok((input, welcomed))
}

/// Deletes the answers kept for retries once a retry can no longer come:
/// a send's after a day, everything else's when the mailbox's time to live
/// has passed. The sweeper's `idempotency` job.
pub async fn forget(app: &AppState, now: OffsetDateTime) -> ApiResult<u64> {
    let sends = (now - SEND_ANSWER_KEPT).unix_timestamp();
    let sent = app.store.idempotency_expire(SEND_SCOPE.to_owned(), sends);
    let sent = sent.await?;
    let kept = time::Duration::days(i64::from(app.config.mailbox_ttl_days));
    let before = (now - kept).unix_timestamp();
    let rest = app.store.idempotency_expire(String::new(), before).await?;
    Ok(sent + rest)
}

/// Deletes the groups no live device has been in since the mailbox's time
/// to live. A quiet group someone is still in
/// stays, for years if it must. The cells of its members elsewhere are told
/// they left. The sweeper's `groups` job.
pub async fn ended(app: &AppState, now: OffsetDateTime) -> ApiResult<u64> {
    let kept = time::Duration::days(i64::from(app.config.mailbox_ttl_days));
    let since = (now - kept).unix_timestamp();
    let scopes = &[COMMIT_SCOPE, SEND_SCOPE];
    let ended = app
        .store
        .groups_ended(scopes, (since, now.unix_timestamp()));
    let ended = ended.await?;
    if ended > 0 {
        handoff::kick(app);
    }
    Ok(ended)
}
