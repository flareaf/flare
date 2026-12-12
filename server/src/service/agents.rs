//! Agents (docs/guidelines/agents.md A1 to A5; ARCHITECTURE.md §6): what a
//! sponsor's device does with its agents, the check of an agent's
//! credential, and the check behind the `agentToken` scheme. A token is
//! hashed before its selector is looked up and compared in constant time
//! (docs/guidelines/keys.md K3, K4); revoking ends both of an agent's
//! proofs at once.

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::address::{AgentId, GroupId};
use crate::api::delivery::agent_ops::{Agent, AgentCredential};
use crate::api::wire::rfc3339;
use crate::auth::credential::{self, Credential, CredentialKind};
use crate::auth::extract::Device;
use crate::auth::tokens::{b64, ct_eq, sha256, split_agent_token, unb64};
use crate::cells::handoff;
use crate::error::{ApiError, ApiResult};
use crate::ratelimit::Class;
use crate::refusal;
use crate::service::keys::packages;
use crate::service::mailbox::{arrived, uninterrupted};
use crate::state::AppState;
use crate::store::StoreError;
use crate::store::agents::{AgentRow, Renewal};

/// Messages a minute the server accepts from a new agent.
pub const RATE_PER_MINUTE: u32 = 60;
/// The furthest ahead a credential may end (A3).
const MAX_DAYS: i64 = 30;

fn missing() -> ApiError {
    ApiError::NotFound(refusal::NO_SUCH_AGENT)
}

/// Whether this cell offers agents (`FLARE_AGENTS`, docs/guidelines/agents.md
/// A7): off, every pairing, renewal and agent's proof is refused with 503.
pub fn offered(app: &AppState) -> ApiResult<()> {
    if app.config.agents {
        Ok(())
    } else {
        Err(ApiError::Unavailable(refusal::AGENTS_NOT_OFFERED))
    }
}

/// The id, if it parses and is this cell's (C2).
fn local(app: &AppState, agent_id: &str) -> ApiResult<AgentId> {
    let id: AgentId = agent_id.parse().map_err(|_| missing())?;
    if id.is_local(&app.config) {
        Ok(id)
    } else {
        Err(missing())
    }
}

/// The envelope must be an agent's, signed by the caller, and end within
/// 30 days; the stated `expires_at` must be the envelope's not-after (A3).
pub fn check_credential(
    b64: &str,
    expires_at: &str,
    sponsor: &[u8; 32],
    now: i64,
) -> ApiResult<Credential> {
    let cred =
        credential::parse_b64(b64).map_err(|_| ApiError::Unprocessable(refusal::CREDENTIAL))?;
    let stated = OffsetDateTime::parse(expires_at, &Rfc3339)
        .map_err(|_| ApiError::Unprocessable(refusal::EXPIRES_AT))?;
    let ok = cred.kind == CredentialKind::Agent
        && &cred.identity_key == sponsor
        && cred.not_after == Some(stated.unix_timestamp())
        && cred
            .not_after
            .is_some_and(|end| end > now && end <= now + MAX_DAYS * 86_400);
    if ok {
        Ok(cred)
    } else {
        Err(ApiError::Unprocessable(refusal::SPONSOR_SIGNATURE))
    }
}

pub fn to_api(row: AgentRow) -> ApiResult<Agent> {
    Ok(Agent {
        agent_id: row.agent_id.to_string(),
        expires_at: rfc3339(row.expires_at)?,
        revoked_at: row.revoked_at.map(rfc3339).transpose()?,
        last_seen_at: row.last_seen_at.map(rfc3339).transpose()?,
        rate_per_minute: row.rate_per_minute,
        agent_key: b64(&row.subject_key),
    })
}

/// The agents the caller's account sponsors.
pub async fn list(app: &AppState, device: &Device) -> ApiResult<Vec<Agent>> {
    let rows = app.store.agents_of(device.identity_key).await?;
    rows.into_iter().map(to_api).collect()
}

/// A credential re-signed for the same key, with key packages the sponsor
/// already holds.
pub async fn renew(
    app: &AppState,
    device: &Device,
    agent_id: &str,
    body: AgentCredential,
) -> ApiResult<Agent> {
    let id = local(app, agent_id)?;
    let now = app.clock.unix();
    let cred = check_credential(
        &body.credential,
        &body.expires_at,
        &device.identity_key,
        now,
    )?;
    let key_packages = packages(app, &body.key_packages)?;
    let envelope = unb64(&body.credential).ok_or(ApiError::Unprocessable(refusal::CREDENTIAL))?;
    let renewal = Renewal {
        credential: envelope,
        subject_key: cred.subject_key,
        not_after: cred.not_after.unwrap_or(now),
        key_packages,
    };
    let renewed = app
        .store
        .agent_renew(device.identity_key, id, renewal, now)
        .await;
    let row = renewed.map_err(|error| match error {
        StoreError::NotFound => missing(),
        StoreError::Conflict => ApiError::Unprocessable(refusal::CREDENTIAL),
        StoreError::Full => ApiError::Conflict(refusal::KEY_PACKAGES_KEPT),
        StoreError::Refused(refusal::RENEWAL_OUTDATED) => {
            ApiError::Conflict(refusal::RENEWAL_OUTDATED)
        }
        other => other.into(),
    })?;
    to_api(row)
}

/// Revokes the agent and removes its device in one write, and wakes its
/// open stream, which reads once more and ends (A4).
pub async fn revoke(app: &AppState, device: &Device, agent_id: &str) -> ApiResult<()> {
    let id = local(app, agent_id)?;
    let (app, sponsor, now) = (app.clone(), device.identity_key, app.clock.unix());
    uninterrupted(async move {
        let revoked = app.store.agent_revoke(sponsor, id, now).await;
        let mailbox_id = revoked.map_err(|error| match error {
            StoreError::NotFound => missing(),
            other => other.into(),
        })?;
        if let Some(mailbox_id) = mailbox_id {
            arrived(&app, mailbox_id);
            handoff::kick(&app);
        }
        Ok(())
    })
    .await
}

/// The agent an `agentToken` bearer proves, if it may send into `group`
/// now, charged one send at its own rate (A1, A2). Every failure to prove
/// is the same 401, and the bearer is in no answer and no log line.
pub async fn authorize(
    app: &AppState,
    bearer: &str,
    group: Option<&GroupId>,
) -> ApiResult<AgentId> {
    // The switch is public in `GET /v1/cell`: a cell without agents reads
    // no token.
    offered(app)?;
    let refuse = ApiError::Unauthorized(refusal::AGENT_TOKEN);
    // The shape is public: a bearer of another one is refused at once.
    let (selector, _) = split_agent_token(bearer).ok_or(refuse)?;
    // Hashed before the lookup, whatever it finds, and compared in constant
    // time, against zeros when there is no row (K4). A known selector still
    // costs a row decode an unknown one skips: the selector is no secret,
    // the secret is the 256 bits behind it.
    let hash = sha256(bearer.as_bytes());
    let row = app.store.agent_by_selector(selector.to_owned()).await?;
    let stored = row.as_ref().map_or([0u8; 32], |row| row.token_hash);
    let matches = ct_eq(&hash, &stored);
    let row = row.filter(|_| matches).ok_or(refuse)?;
    // Proven: from here on the answer may say what the token cannot do.
    let forbidden = ApiError::Forbidden(refusal::AGENT_NOT_FOR_GROUP);
    if row.suspended {
        return Err(ApiError::Forbidden(refusal::ACCOUNT_SUSPENDED));
    }
    if row.revoked_at.is_some() || row.expires_at <= app.clock.unix() {
        return Err(forbidden);
    }
    if let Some(group) = group {
        let member = app
            .store
            .group_has_agent(group.clone(), row.agent_id.to_string());
        if !member.await? {
            return Err(forbidden);
        }
    }
    let class = Class::AgentSend {
        per_minute: row.rate_per_minute,
    };
    app.limiter
        .check(class, &row.agent_id.to_string(), app.clock.now())?;
    Ok(row.agent_id)
}
