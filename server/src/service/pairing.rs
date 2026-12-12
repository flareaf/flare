//! Pairing an agent (docs/guidelines/agents.md A1 to A5;
//! docs/guidelines/delivery.md D5; ARCHITECTURE.md §6, D12): the host
//! opens a pairing and gets a code, the sponsor's device finds it and
//! answers, the host leaves its sealed details signed by the agent's key,
//! and the device that answered decides. Everything the two sides exchange
//! is opaque here. The host proves its later calls with a claim secret, and
//! only a read that carries it is given the agent's token, once. A wait is
//! held on `app.pairings` until the pairing changes, ends or the server
//! stops.

use std::time::Duration;

use crate::address::{DeviceId, PairingId};
use crate::api::delivery::agent_ops::Agent;
use crate::api::delivery::agents::{
    NewPairing, Pairing, PairingAnswer, PairingDecision, PairingDetails, PairingState,
};
use crate::api::wire::rfc3339;
use crate::auth::extract::Device;
use crate::auth::proved_by;
use crate::auth::signature::SignedRequest;
use crate::auth::tokens::{b64, ct_eq, mint_agent_token, sha256, unb64};
use crate::cells::pairing::{self, agent_refused};
use crate::error::{ApiError, ApiResult};
use crate::ratelimit::Class;
use crate::refusal::{self, Refusal};
use crate::service::agents::{RATE_PER_MINUTE, check_credential};
use crate::service::keys::packages;
use crate::service::mailbox::uninterrupted;
use crate::state::AppState;
use crate::store::StoreError;
use crate::store::accounts::{DeviceKind, NewDeviceRow};
use crate::store::agents::NewAgent;
use crate::store::pairings::{PairingOutcome, PairingRow, decided};

/// How long a pairing is open.
pub const PAIRING_SECONDS: i64 = 600;
/// The most `hello`, `answer` and `reply` may hold: X-Wing keys fit.
pub(crate) const MAX_EXCHANGE_BYTES: usize = 4096;
/// The most `details` may hold: a key package's 16 KiB.
const MAX_DETAILS_BYTES: usize = 16 * 1024;

/// The first digit of this cell's codes: its `FLARE_CELL_NUMBER`.
pub fn cell_number(app: &AppState) -> u8 {
    app.config.cell_number
}

pub(crate) fn missing() -> ApiError {
    ApiError::NotFound(refusal::NO_SUCH_PAIRING)
}

/// The id, if it parses and is this cell's (C2): a cell looks up only its
/// own pairings.
pub(crate) fn local(app: &AppState, id: &str) -> ApiResult<PairingId> {
    let id: PairingId = id.parse().map_err(|_| missing())?;
    if id.is_local(&app.config) {
        Ok(id)
    } else {
        Err(missing())
    }
}

/// The bytes of base64url text, at most `max` of them.
pub(crate) fn opaque(text: &str, max: usize, what: Refusal) -> ApiResult<Vec<u8>> {
    let bytes = unb64(text).filter(|bytes| bytes.len() <= max);
    bytes.ok_or(ApiError::Unprocessable(what))
}

/// What a step's outcome answers. `wrong` is its 409.
pub(crate) fn outcome(done: PairingOutcome, wrong: Refusal) -> ApiResult<()> {
    match done {
        PairingOutcome::Done => Ok(()),
        PairingOutcome::Unknown => Err(missing()),
        PairingOutcome::Ended => Err(ApiError::Gone(refusal::PAIRING_ENDED)),
        PairingOutcome::WrongState => Err(ApiError::Conflict(wrong)),
        PairingOutcome::OtherKey => Err(ApiError::Unprocessable(refusal::CREDENTIAL_OTHER_KEY)),
    }
}

/// Whether the `Flare-Pairing-Claim` header proves the host: `None`
/// without one, `Some(false)` for one that does not decode or match.
pub fn claim_ok(row: &PairingRow, header: Option<&str>) -> Option<bool> {
    let secret = unb64(header?);
    Some(secret.is_some_and(|secret| ct_eq(&sha256(&secret), &row.claim_hash)))
}

/// Where the pairing stands at `now`: a live state past its end is
/// `expired`; a decided one stays as it was decided.
fn state(row: &PairingRow, now: i64) -> PairingState {
    if row.expires_at <= now && !decided(row.state) {
        PairingState::Expired
    } else {
        row.state
    }
}

/// The pairing as the API shows it. The token only `with_claim`, and never
/// at or after the end; the agent's id only `with_claim`: the sponsor has
/// it from its decision, and nobody else who holds the pairing id may
/// follow it to the agent.
fn to_api(row: PairingRow, with_claim: bool, now: i64) -> ApiResult<Pairing> {
    let state = state(&row, now);
    let live = matches!(
        state,
        PairingState::Waiting | PairingState::Answered | PairingState::Detailed
    );
    let token = row
        .token_once
        .filter(|_| with_claim && row.expires_at > now);
    Ok(Pairing {
        pairing_id: row.pairing_id,
        code_selector: row.code_selector.filter(|_| live).unwrap_or_default(),
        expires_at: rfc3339(row.expires_at)?,
        state,
        hello: b64(&row.hello),
        answer: row.answer.as_deref().map(b64),
        details: row.details.as_deref().map(b64),
        reply: row.reply.as_deref().map(b64),
        agent_id: row.agent_id.filter(|_| with_claim),
        delivery_token: token,
    })
}

/// Opens a pairing for ten minutes, with a code no live pairing holds.
pub async fn open(app: &AppState, body: NewPairing) -> ApiResult<Pairing> {
    let hello = opaque(&body.hello, MAX_EXCHANGE_BYTES, refusal::HELLO)?;
    let claim_hash = unb64(&body.claim_hash).and_then(|bytes| bytes.try_into().ok());
    let claim_hash: [u8; 32] = claim_hash.ok_or(ApiError::Unprocessable(refusal::CLAIM_HASH))?;
    let id = PairingId::new(&app.config.cell_host).map_err(|_| ApiError::Internal("pairing id"))?;
    let now = app.clock.unix();
    let expires_at = now + PAIRING_SECONDS;
    let opened = app.store.pairing_open(
        id.clone(),
        hello,
        claim_hash,
        expires_at,
        now,
        cell_number(app),
    );
    let code = opened.await.map_err(|error| match error {
        StoreError::Conflict => ApiError::Unavailable(refusal::NO_CODE_FREE),
        other => other.into(),
    })?;
    Ok(Pairing {
        pairing_id: id.to_string(),
        code_selector: code,
        expires_at: rfc3339(expires_at)?,
        state: PairingState::Waiting,
        hello: body.hello,
        answer: None,
        details: None,
        reply: None,
        agent_id: None,
        delivery_token: None,
    })
}

/// Charges a code lookup, found or not, to the caller's account and to its
/// network, before the store is asked: a refusal then says nothing about
/// the code, and Sybil accounts share one budget. A cell that forwards a
/// lookup charges it here, where the account is known (C7).
pub fn charge_find(app: &AppState, account: &str, network: &str) -> ApiResult<()> {
    let at = app.clock.now();
    app.limiter.check(Class::PairingFind, account, at)?;
    app.limiter
        .check(Class::PairingFind, &format!("{network}#find"), at)
}

/// The waiting pairing with this code; the lookup is already charged.
pub async fn find(app: &AppState, code: String) -> ApiResult<Pairing> {
    let now = app.clock.unix();
    let row = app.store.pairing_by_code(code, now).await?;
    let row = row.ok_or(ApiError::NotFound(refusal::NO_AGENT_WAITING))?;
    to_api(row, false, now)
}

/// Leaves the sponsor's half, recording the device that answered.
pub async fn answer(
    app: &AppState,
    device_id: &DeviceId,
    id: &str,
    body: PairingAnswer,
) -> ApiResult<()> {
    let id = local(app, id)?;
    let answer = opaque(&body.answer, MAX_EXCHANGE_BYTES, refusal::ANSWER)?;
    let (app, by, now) = (app.clone(), device_id.to_string(), app.clock.unix());
    uninterrupted(async move {
        let key = id.to_string();
        let done = app.store.pairing_answer(id, answer, by, now).await?;
        outcome(done, refusal::ALREADY_ANSWERED)?;
        app.pairings.notify(&key);
        Ok(())
    })
    .await
}

/// Leaves the host's sealed details, signed by the agent's own key: the
/// key is proved before anything about the pairing is read.
pub async fn details(
    app: &AppState,
    signed: &SignedRequest,
    id: &str,
    claim: Option<&str>,
    body: PairingDetails,
) -> ApiResult<()> {
    let agent_key = unb64(&body.agent_key).and_then(|bytes| bytes.try_into().ok());
    let agent_key: [u8; 32] = agent_key.ok_or(ApiError::Unprocessable(refusal::AGENT_KEY))?;
    proved_by(app, signed, &agent_key).await?;
    let id = local(app, id)?;
    let now = app.clock.unix();
    let row = app
        .store
        .pairing_get(id.clone())
        .await?
        .ok_or_else(missing)?;
    // The claim before the state: a 409 would tell anyone with the id how
    // far the pairing has got.
    if claim_ok(&row, claim) != Some(true) {
        return Err(ApiError::Forbidden(refusal::PAIRING_CLAIM));
    }
    let wrong = refusal::DETAILS_NOT_EXPECTED;
    if row.expires_at <= now || decided(row.state) {
        return Err(ApiError::Gone(refusal::PAIRING_ENDED));
    }
    if row.state != PairingState::Answered {
        return Err(ApiError::Conflict(wrong));
    }
    let details = opaque(&body.details, MAX_DETAILS_BYTES, refusal::DETAILS)?;
    let app = app.clone();
    uninterrupted(async move {
        let key = id.to_string();
        let done = app
            .store
            .pairing_details(id, details, agent_key, now)
            .await?;
        outcome(done, wrong)?;
        app.pairings.notify(&key);
        Ok(())
    })
    .await
}

/// An approval's reply, credential and key packages, checked against the
/// sponsor's device; the agent has an id homed here and no token yet.
pub(crate) fn prepare(
    app: &AppState,
    device: &Device,
    body: PairingDecision,
    now: i64,
) -> ApiResult<(Vec<u8>, NewAgent, Agent)> {
    let reply = body.reply.ok_or(ApiError::Unprocessable(refusal::REPLY))?;
    let reply = opaque(&reply, MAX_EXCHANGE_BYTES, refusal::REPLY)?;
    let credential = body
        .credential
        .ok_or(ApiError::Unprocessable(refusal::CREDENTIAL))?;
    let cred = check_credential(
        &credential.credential,
        &credential.expires_at,
        &device.identity_key,
        now,
    )?;
    let key_packages = packages(app, &credential.key_packages)?;
    let envelope =
        unb64(&credential.credential).ok_or(ApiError::Unprocessable(refusal::CREDENTIAL))?;
    let agent_id =
        DeviceId::new(&app.config.cell_host).map_err(|_| ApiError::Internal("agent id"))?;
    let expires_at = cred.not_after.unwrap_or(now);
    let made = Agent {
        agent_id: agent_id.to_string(),
        expires_at: rfc3339(expires_at)?,
        revoked_at: None,
        last_seen_at: None,
        rate_per_minute: RATE_PER_MINUTE,
        agent_key: b64(&cred.subject_key),
    };
    let agent = NewAgent {
        device: NewDeviceRow {
            device_id: agent_id,
            identity_key: device.identity_key,
            kind: DeviceKind::Agent,
            subject_key: cred.subject_key,
            credential: envelope,
            not_after: cred.not_after,
        },
        key_packages,
        token_selector: String::new(),
        token_hash: [0; 32],
        rate_per_minute: RATE_PER_MINUTE,
    };
    Ok((reply, agent, made))
}

/// Approves or refuses, for the device that answered and no other. An
/// approval makes the agent, for the key the host proved, and answers it.
/// A pairing on another cell is decided through that cell (A6).
pub async fn decide(
    app: &AppState,
    device: &Device,
    id: &str,
    body: PairingDecision,
) -> ApiResult<Option<Agent>> {
    let id: PairingId = id.parse().map_err(|_| missing())?;
    if !id.is_local(&app.config) {
        if app.peers.get(id.address().host()).is_none() {
            return Err(missing());
        }
        return pairing::decide_elsewhere(app, device, &id, body).await;
    }
    let (by, now) = (device.device_id.to_string(), app.clock.unix());
    if !body.approve {
        let app = app.clone();
        return uninterrupted(async move {
            let key = id.to_string();
            let done = app.store.pairing_refuse(id, by, now).await?;
            outcome(done, refusal::NOT_WAITING)?;
            app.pairings.notify(&key);
            Ok(None)
        })
        .await;
    }
    let (reply, mut agent, made) = prepare(app, device, body, now)?;
    let minted = mint_agent_token();
    agent.token_selector = minted.selector;
    agent.token_hash = minted.hash;
    let app = app.clone();
    uninterrupted(async move {
        let key = id.to_string();
        let approved = app
            .store
            .pairing_approve(id, by, agent, reply, minted.text, now)
            .await;
        let done = approved.map_err(agent_refused)?;
        outcome(done, refusal::NOT_WAITING)?;
        app.pairings.notify(&key);
        Ok(Some(made))
    })
    .await
}

/// The pairing, held for up to `limit` while it is in the state `after`:
/// until it changes, ends or the server stops. Only a read that proved the
/// claim is given the token, and the read that gives it takes it.
pub async fn wait(
    app: &AppState,
    id: &str,
    after: PairingState,
    claim: Option<&str>,
    limit: Duration,
) -> ApiResult<Pairing> {
    let id = local(app, id)?;
    // A place on the pairing, and its wake-up taken before the read (D5).
    let parked = app.pairings.park(id.to_string());
    let woken = parked.woken();
    let now = app.clock.unix();
    let row = app
        .store
        .pairing_get(id.clone())
        .await?
        .ok_or_else(missing)?;
    let claimed = claim_ok(&row, claim);
    if claimed == Some(false) {
        return Err(ApiError::Forbidden(refusal::PAIRING_CLAIM));
    }
    if state(&row, now) == after && !limit.is_zero() {
        let left = Duration::from_secs(u64::try_from(row.expires_at - now).unwrap_or(0));
        tokio::select! {
            () = woken => {}
            () = tokio::time::sleep(limit.min(left)) => {}
            // The server is stopping: answer now.
            () = app.closing.begun() => {}
        }
    }
    // Always answer from the store, and write only when there is something
    // to take: the host's token, or what an ended pairing still holds. A
    // read nobody signed is otherwise never a write.
    let now = app.clock.unix();
    let row = app
        .store
        .pairing_get(id.clone())
        .await?
        .ok_or_else(missing)?;
    let left_over = row.token_once.is_some() || row.code_selector.is_some();
    let take = if now >= row.expires_at {
        left_over
    } else {
        claimed == Some(true) && row.token_once.is_some()
    };
    let row = if take {
        app.store.pairing_take(id, now).await?.ok_or_else(missing)?
    } else {
        row
    };
    to_api(row, claimed == Some(true), now)
}
