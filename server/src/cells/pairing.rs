//! A pairing whose sponsor lives on another cell (docs/guidelines/agents.md A2, A5, A6; cells.md C5).
//!
//! The pairing is on the cell its host opened it on; the agent lives on the
//! cell of the account that sponsors it. The sponsor's device decides on
//! its own cell, which checks all it can, tells the pairing's cell in one
//! request, and only then makes the agent. The pairing's cell mints the
//! token for the host to read once and answers its selector and hash: the
//! token itself never leaves it.

use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};

use crate::address::{DeviceId, PairingId};
use crate::api::delivery::agent_ops::Agent;
use crate::api::delivery::agents::PairingDecision;
use crate::api::delivery::cells::{PairingMinted, PairingVerdict};
use crate::auth::extract::{Device, PeerCell};
use crate::auth::tokens::{b64, mint_agent_token, unb64};
use crate::cells::peers::{ANSWER_CAP, read_capped};
use crate::error::{ApiError, ApiResult};
use crate::refusal;
use crate::service::mailbox::uninterrupted;
use crate::service::pairing::{MAX_EXCHANGE_BYTES, local, missing, opaque, outcome, prepare};
use crate::state::AppState;
use crate::store::StoreError;
use crate::store::agents::MAX_AGENTS;
use crate::store::pairings::Approval;

/// What the sponsor's cell answers when the pairing's cell does not.
const SILENT: ApiError = ApiError::Unavailable(refusal::PAIRING_CELL_UNAVAILABLE);

/// What `agent_insert` and `pairing_approve` refuse, as the sponsor hears it.
pub(crate) fn agent_refused(error: StoreError) -> ApiError {
    match error {
        StoreError::Conflict => ApiError::Conflict(refusal::AGENT_KEY_EXISTS),
        StoreError::Full => ApiError::Conflict(refusal::TOO_MANY_AGENTS),
        other => other.into(),
    }
}

/// On the pairing's cell: the decision the sponsor's cell `from` sends. Its
/// device, and the agent it makes, must be homed on `from`. An approval
/// answers the minted token's selector and hash and the key the host
/// proved; a refusal answers nothing.
pub async fn decided(
    app: &AppState,
    from: &PeerCell,
    id: &str,
    verdict: PairingVerdict,
) -> ApiResult<Option<PairingMinted>> {
    let forbid = ApiError::Forbidden(refusal::NOT_HOMED_ON_SIGNER);
    let homed = |text: &str| {
        let id: DeviceId = text.parse().ok()?;
        id.address()
            .host()
            .eq_ignore_ascii_case(&from.host)
            .then_some(id)
    };
    let by = homed(&verdict.device_id).ok_or(forbid)?.to_string();
    let agent_id = match &verdict.agent_id {
        Some(text) => Some(homed(text).ok_or(forbid)?),
        None => None,
    };
    let id = local(app, id)?;
    let (app, now) = (app.clone(), app.clock.unix());
    if !verdict.approve {
        return uninterrupted(async move {
            let key = id.to_string();
            let done = app.store.pairing_refuse(id, by, now).await?;
            outcome(done, refusal::NOT_WAITING)?;
            app.pairings.notify(&key);
            Ok(None)
        })
        .await;
    }
    let agent_id = agent_id.ok_or(ApiError::Unprocessable(refusal::VERDICT_AGENT_ID))?;
    let agent_key = verdict.agent_key.as_deref().and_then(unb64);
    let agent_key: [u8; 32] = agent_key
        .and_then(|key| key.try_into().ok())
        .ok_or(ApiError::Unprocessable(refusal::VERDICT_AGENT_KEY))?;
    let reply = verdict
        .reply
        .ok_or(ApiError::Unprocessable(refusal::REPLY))?;
    let reply = opaque(&reply, MAX_EXCHANGE_BYTES, refusal::REPLY)?;
    uninterrupted(async move {
        let key = id.to_string();
        let minted = mint_agent_token();
        let approval = Approval {
            by_device: by,
            agent_key,
            agent_id: agent_id.to_string(),
            reply,
            token: minted.text,
        };
        let done = app.store.pairing_approve_for(id, approval, now).await?;
        outcome(done, refusal::NOT_WAITING)?;
        app.pairings.notify(&key);
        Ok(Some(PairingMinted {
            token_selector: minted.selector,
            token_hash: b64(&minted.hash),
            agent_key: b64(&agent_key),
        }))
    })
    .await
}

/// On the sponsor's cell: decides the pairing `id`, which is on another
/// cell. Everything this cell can check is checked before the pairing's
/// cell is asked; the agent is made here only once that cell approved.
pub async fn decide_elsewhere(
    app: &AppState,
    device: &Device,
    id: &PairingId,
    body: PairingDecision,
) -> ApiResult<Option<Agent>> {
    let mut verdict = PairingVerdict {
        device_id: device.device_id.to_string(),
        approve: body.approve,
        agent_id: None,
        agent_key: None,
        reply: None,
    };
    if !body.approve {
        tell(app, id, &verdict).await?;
        return Ok(None);
    }
    let now = app.clock.unix();
    let (reply, mut agent, made) = prepare(app, device, body, now)?;
    let subject_key = agent.device.subject_key;
    if app.store.key_registered(subject_key).await? {
        return Err(ApiError::Conflict(refusal::AGENT_KEY_EXISTS));
    }
    if app.store.live_agents(device.identity_key, now).await? >= MAX_AGENTS {
        return Err(ApiError::Conflict(refusal::TOO_MANY_AGENTS));
    }
    verdict.agent_id = Some(agent.device.device_id.to_string());
    verdict.agent_key = Some(b64(&subject_key));
    verdict.reply = Some(b64(&reply));
    let (app, id) = (app.clone(), id.clone());
    // A sponsor who hangs up after the pairing's cell approved still gets
    // its agent.
    uninterrupted(async move {
        let minted = tell(&app, &id, &verdict).await?;
        let minted = minted.ok_or(SILENT)?;
        // The key the host proved to the pairing's cell is the one an
        // account may register as its agent (A5).
        if unb64(&minted.agent_key).as_deref() != Some(subject_key.as_slice()) {
            return Err(ApiError::Unprocessable(refusal::CREDENTIAL_OTHER_KEY));
        }
        let hash = unb64(&minted.token_hash).and_then(|hash| hash.try_into().ok());
        agent.token_hash = hash.ok_or(SILENT)?;
        agent.token_selector = minted.token_selector;
        app.store
            .agent_insert(agent, now)
            .await
            .map_err(agent_refused)?;
        Ok(Some(made))
    })
    .await
}

/// Sends `verdict` to the pairing's cell, and answers what it answered: the
/// minted token for a 200, nothing for a 204, its refusal otherwise.
async fn tell(
    app: &AppState,
    id: &PairingId,
    verdict: &PairingVerdict,
) -> ApiResult<Option<PairingMinted>> {
    let body = serde_json::to_vec(verdict).map_err(|_| ApiError::Internal("verdict body"))?;
    let mut headers = HeaderMap::new();
    let json = HeaderValue::from_static("application/json");
    headers.insert(header::CONTENT_TYPE, json);
    let path = format!("/v1/cells/pairings/{id}/decision");
    let host = id.address().host();
    let sent = app
        .peer_client
        .send(host, Method::PUT, &path, headers, Bytes::from(body));
    let response = sent.await?;
    match response.status() {
        StatusCode::OK => {
            let bytes = read_capped(response, ANSWER_CAP)
                .await
                .map_err(|_| SILENT)?;
            Ok(Some(serde_json::from_slice(&bytes).map_err(|_| SILENT)?))
        }
        StatusCode::NO_CONTENT => Ok(None),
        StatusCode::NOT_FOUND => Err(missing()),
        StatusCode::CONFLICT => Err(ApiError::Conflict(refusal::NOT_WAITING)),
        StatusCode::GONE => Err(ApiError::Gone(refusal::PAIRING_ENDED)),
        StatusCode::UNPROCESSABLE_ENTITY => {
            Err(ApiError::Unprocessable(refusal::CREDENTIAL_OTHER_KEY))
        }
        _ => Err(SILENT),
    }
}
