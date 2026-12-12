//! Engagement invites (docs/guidelines/keys.md K13; docs/guidelines/agents.md
//! A7, A8, A10; docs/guidelines/envelopes.md E9; docs/guidelines/delivery.md
//! D5, D15): a person's device in a room opens one seat, any member device
//! keeps its sealed bundle at the room's newest epoch, the link's holder
//! fetches it, declines it or takes it with an external commit, and the
//! sweeper ends it. The cell never reads the
//! bundle, and nothing about an invite is logged.

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::address::Address;
use crate::address::GroupId;
use crate::api::delivery::engagements::{
    BundleUpdate, EngagementBundle, EngagementCreated, JoinRequest, NewEngagement,
};
use crate::api::delivery::groups::Group;
use crate::api::wire::rfc3339;
use crate::auth::extract::{Caller, Device, EngagementBearer};
use crate::auth::tokens::{b64, unb64};
use crate::cells::forward::Forwarded;
use crate::cells::handoff;
use crate::error::{ApiError, ApiResult};
use crate::ratelimit::{self, Class};
use crate::refusal;
use crate::service::mailbox::{arrived, uninterrupted};
use crate::state::AppState;
use crate::store::StoreError;
use crate::store::engagements::{JoinInput, NewEngagement as NewRow, SeatProof, Signer};
use crate::store::groups::Joiner;

/// The most bytes a sealed bundle has (E9).
pub const MAX_BUNDLE_BYTES: usize = 262_144;
/// The latest end an invite may have, from when it is opened.
pub const MAX_LIFETIME_SECS: i64 = 30 * 86_400;

/// 32 bytes as a body carries them.
fn bytes32(text: &str) -> Option<[u8; 32]> {
    unb64(text)?.try_into().ok()
}

/// The refusals the store names, as the client is told them.
fn refused(error: StoreError) -> ApiError {
    match error {
        StoreError::Refused(refusal::NOT_A_MEMBER) => ApiError::Forbidden(refusal::NOT_A_MEMBER),
        StoreError::Refused(refusal::ENGAGEMENT_GONE) => ApiError::Gone(refusal::ENGAGEMENT_GONE),
        StoreError::Refused(refusal::STALE_EPOCH) => ApiError::Conflict(refusal::STALE_EPOCH),
        StoreError::Refused(refusal::EPOCH) => ApiError::Unprocessable(refusal::EPOCH),
        StoreError::Refused(refusal::NOT_RECIPIENT) => ApiError::Forbidden(refusal::NOT_RECIPIENT),
        StoreError::Refused(refusal::MEMBER_REF) => ApiError::Unprocessable(refusal::MEMBER_REF),
        StoreError::Refused(refusal::REVOKED_AGENT_IN_GROUP) => {
            ApiError::Conflict(refusal::REVOKED_AGENT_IN_GROUP)
        }
        // The room's epoch is not the one the commit ends: the client
        // fetches the bundle again and builds a new commit.
        StoreError::Conflict => ApiError::Conflict(refusal::STALE_EPOCH),
        StoreError::Full => ApiError::Unprocessable(refusal::GROUP_FULL),
        other => other.into(),
    }
}

fn signer(caller: &Caller) -> Signer {
    Signer {
        device_id: caller.device_id.to_string(),
        mailbox_id: caller.mailbox_id,
    }
}

/// Opens a seat in a room the signing person's device is in. Charged to
/// the account, after the signature.
pub async fn register(
    app: &AppState,
    device: &Device,
    body: NewEngagement,
) -> ApiResult<EngagementCreated> {
    device.person()?;
    let account = b64(&device.identity_key);
    app.limiter
        .check(Class::EngagementCreate, &account, app.clock.now())?;
    let group_id: GroupId = body
        .group_id
        .parse()
        .map_err(|_| ApiError::Unprocessable(refusal::GROUP))?;
    let secret_hash =
        bytes32(&body.secret_hash).ok_or(ApiError::Unprocessable(refusal::SECRET_HASH))?;
    let recipient = match &body.recipient {
        Some(text) => Some(bytes32(text).ok_or(ApiError::Unprocessable(refusal::IDENTITY_KEY))?),
        None => None,
    };
    let now = app.clock.unix();
    let expires_at = OffsetDateTime::parse(&body.expires_at, &Rfc3339)
        .map(OffsetDateTime::unix_timestamp)
        .ok()
        .filter(|end| *end > now && *end <= now + MAX_LIFETIME_SECS)
        .ok_or(ApiError::Unprocessable(refusal::EXPIRES_AT))?;
    let new = NewRow {
        group_id: group_id.to_string(),
        secret_hash,
        recipient,
        expires_at,
    };
    let signer = Signer {
        device_id: device.device_id.to_string(),
        mailbox_id: device.mailbox_id,
    };
    let number = app.config.cell_number;
    let selector = app.store.engagement_register(new, signer, number, now);
    let selector = selector.await.map_err(|error| match error {
        // Three draws of 75 bits all taken: not a refusal of the request.
        StoreError::Conflict => ApiError::Internal("no free selector"),
        other => refused(other),
    })?;
    Ok(EngagementCreated { selector })
}

/// Stores the bundle sealed at `epoch`, from any member device of the room,
/// a person's or the agent's: whoever commits while the seat is open seals
/// it again.
pub async fn replace_bundle(
    app: &AppState,
    caller: &Caller,
    selector: String,
    body: BundleUpdate,
) -> ApiResult<()> {
    let bundle = unb64(&body.bundle).ok_or(ApiError::Unprocessable(refusal::CIPHERTEXT))?;
    if bundle.len() > MAX_BUNDLE_BYTES {
        return Err(ApiError::TooLarge(refusal::BUNDLE_TOO_LARGE));
    }
    let now = app.clock.unix();
    let stored =
        app.store
            .engagement_replace_bundle(selector, signer(caller), body.epoch, bundle, now);
    stored.await.map_err(refused)
}

/// Closes an open seat, from a person's device in the room. An unknown or
/// closed invite is answered the same.
pub async fn withdraw(app: &AppState, caller: &Caller, selector: String) -> ApiResult<()> {
    caller.person()?;
    let now = app.clock.unix();
    let withdrawn = app.store.engagement_withdraw(selector, signer(caller), now);
    withdrawn.await.map_err(refused)
}

/// The sealed bundle, for the link's holder.
pub async fn fetch(app: &AppState, bearer: &EngagementBearer) -> ApiResult<EngagementBundle> {
    let now = app.clock.unix();
    let bundle = app.store.engagement_bundle(bearer.selector.clone(), now);
    // An invite no member has stored a bundle for yet is not one a link
    // was given out for.
    let bundle = bundle
        .await?
        .ok_or(ApiError::Gone(refusal::ENGAGEMENT_GONE))?;
    Ok(EngagementBundle {
        bundle: b64(&bundle.bytes),
        epoch: bundle.epoch,
        expires_at: rfc3339(bundle.expires_at)?,
    })
}

/// Closes the seat for the link's holder and tells the room. The write and
/// its wakes are one piece (D5).
pub async fn decline(app: &AppState, bearer: EngagementBearer) -> ApiResult<()> {
    let app = app.clone();
    uninterrupted(async move {
        let now = app.clock.unix();
        let declined = app
            .store
            .engagement_decline(bearer.selector, bearer.secret_hash, now);
        wake(&app, declined.await.map_err(refused)?);
        Ok(())
    })
    .await
}

/// Takes the seat with an external commit, for a person's device: the
/// signer on this cell, or the one the cell that forwarded the request
/// stated (`by`). The joiner's reference is on the joiner's own cell. The
/// commit is charged to the room's bytes as a member's is (D20); the cell
/// never reads it.
pub async fn join(
    app: &AppState,
    device: &Device,
    by: Option<Forwarded>,
    bearer: EngagementBearer,
    body: JoinRequest,
) -> ApiResult<Group> {
    device.person()?;
    let commit = unb64(&body.commit).ok_or(ApiError::Unprocessable(refusal::COMMIT_INVALID))?;
    if commit.len() > app.config.max_handshake_bytes {
        return Err(ApiError::TooLarge(refusal::COMMIT_TOO_LARGE));
    }
    let next_token_hash = bytes32(&body.delivery_token_hash)
        .ok_or(ApiError::Unprocessable(refusal::DELIVERY_TOKEN_HASH))?;
    let joiner_cell = by.as_ref().map_or(&app.config.cell_host, |by| &by.by);
    let member_ref: Result<Address, _> = body.member_ref.parse();
    let on_its_cell =
        member_ref.is_ok_and(|at| at.is_reference() && at.host().eq_ignore_ascii_case(joiner_cell));
    if !on_its_cell {
        return Err(ApiError::Unprocessable(refusal::MEMBER_REF));
    }
    let (joiner, device_id) = match by {
        Some(Forwarded { by }) => {
            let device_id = device.device_id.to_string();
            let joiner = Joiner::Elsewhere {
                cell_host: by,
                device_id,
            };
            (joiner, None)
        }
        None => {
            let mailbox_id = device.mailbox_id;
            (
                Joiner::Here { mailbox_id },
                Some(device.device_id.to_string()),
            )
        }
    };
    let cost = ratelimit::kib(commit.len());
    app.limiter
        .check_cost(Class::GroupBytes, &bearer.group_id, cost, app.clock.now())?;
    let seat = SeatProof {
        selector: bearer.selector,
        secret_hash: bearer.secret_hash,
    };
    let input = JoinInput {
        identity_key: device.identity_key,
        device_id,
        epoch: body.epoch,
        commit,
        member_ref: body.member_ref,
        joiner,
        next_token_hash,
    };
    // The write and its wakes are one piece (D5).
    let app = app.clone();
    uninterrupted(async move {
        let joined = app.store.engagement_join(seat, input, app.clock.unix());
        let joined = joined.await.map_err(refused)?;
        wake(&app, joined.woken);
        serde_json::from_slice(&joined.body).map_err(|_| ApiError::Internal("join answer"))
    })
    .await
}

/// On the joiner's cell, after the room's home took a forwarded join: the
/// home hands what the room sends to this cell under the joiner's
/// reference, and this cell now knows which mailbox that is. Nothing can
/// be handed to it before: every member sends at the new epoch only after
/// reading the join's commit.
pub async fn joined_elsewhere(
    app: &AppState,
    device: &Device,
    request: &[u8],
    answer: &[u8],
) -> ApiResult<()> {
    let sent: JoinRequest = serde_json::from_slice(request)
        .map_err(|_| ApiError::Internal("a forwarded join's body"))?;
    let group: Group =
        serde_json::from_slice(answer).map_err(|_| ApiError::Internal("the home's join answer"))?;
    let added =
        app.store
            .engagement_joined_elsewhere(group.group_id, sent.member_ref, device.mailbox_id);
    Ok(added.await?)
}

/// Ends every seat past its end, telling each room, and forgets the ones
/// that ended long enough ago. The sweeper's `engagements` job.
pub async fn expire(app: &AppState, now: OffsetDateTime) -> ApiResult<u64> {
    let expired = app.store.engagements_expire(now.unix_timestamp());
    let (count, woken) = expired.await?;
    wake(app, woken);
    Ok(count)
}

fn wake(app: &AppState, mut woken: Vec<i64>) {
    woken.sort_unstable();
    woken.dedup();
    for mailbox_id in woken {
        arrived(app, mailbox_id);
    }
    handoff::kick(app);
}
