//! The `deliveryToken` and `agentToken` schemes (docs/guidelines/delivery.md
//! D9, D12, D16; docs/guidelines/keys.md K3, K4; docs/guidelines/agents.md
//! A1; ARCHITECTURE.md §5, §6): a member's bearer is 32 bytes the members
//! of a group derive for each epoch. The server holds its hash for the
//! current epoch and the one before, so it can tell a member that is one
//! commit behind from a stranger, and it says the caller is a member and
//! never which one. An agent proves itself with its own token instead, and
//! is known: it may send only into groups a commit added it to, and upload
//! and read their files. A member device may also read a blob of its group
//! with its own signature.

use axum::extract::{FromRequestParts, Path, RawPathParams};
use axum::http::HeaderMap;
use axum::http::request::Parts;

use super::Caller;
use super::bearer::bearer;
use crate::address::{AgentId, GroupId};
use crate::auth::signature::SIGNATURE_INPUT;
use crate::auth::tokens::{ct_eq, sha256, split_agent_token, unb64};
use crate::cells::forward::statement::ForwardedAgent;
use crate::cells::forward::{Forwarded, ForwardedAuth};
use crate::error::ApiError;
use crate::ratelimit::Class;
use crate::refusal;
use crate::service;
use crate::state::AppState;

/// Which of the two epochs the server keeps a token belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenEpoch {
    Current,
    /// One commit behind: the group has moved on since the caller looked.
    Previous,
}

/// A member of the group in the request's path, for a commit.
pub struct GroupToken {
    pub group_id: GroupId,
    pub epoch: TokenEpoch,
    /// The epoch the group was at when the token was checked: the one a
    /// commit with the current token must end.
    pub group_epoch: u64,
}

impl FromRequestParts<AppState> for GroupToken {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, app: &AppState) -> Result<Self, ApiError> {
        let path = Path::<String>::from_request_parts(parts, app).await;
        let Path(text) = path.map_err(|_| ApiError::NotFound(refusal::GROUP))?;
        let group_id = homed_here(&text, app)?;
        let (epoch, group_epoch) = member(&parts.headers, app, &group_id).await?;
        // After the proof, and before the body is read: a commit is queued
        // for every member, so its rate is the group's. A token one epoch
        // old has a bucket of its own: a member the last commit removed
        // still holds it and must not use up the others' commits.
        let group = match epoch {
            TokenEpoch::Current => group_id.to_string(),
            TokenEpoch::Previous => format!("{group_id}#previous"),
        };
        app.limiter
            .check(Class::GroupCommit, &group, app.clock.now())?;
        Ok(GroupToken {
            group_id,
            epoch,
            group_epoch,
        })
    }
}

/// Who may act in a group: the group in the request's path, or, on a route
/// without one, the group its `Flare-Group` header names. A member proves
/// that it holds the group's delivery token, and nothing says which member
/// it is (D9). An agent proves itself with its own token and is known (A1).
pub enum GroupSender {
    Member {
        group_id: GroupId,
        epoch: TokenEpoch,
    },
    Agent {
        agent_id: AgentId,
        /// The group the path or the `Flare-Group` header names.
        group_id: Option<GroupId>,
    },
}

impl GroupSender {
    /// The group, for a caller whose token is the current one: a member's
    /// token one epoch old is the token's 401. Where a send answers 409
    /// (D16), a blob answers this: a cell that is not the group's home can
    /// only ask whether a hash is the current one (D12).
    pub fn current_group(self) -> Result<GroupId, ApiError> {
        let refuse = ApiError::Unauthorized(refusal::DELIVERY_TOKEN);
        match self {
            GroupSender::Member { group_id, epoch } => match epoch {
                TokenEpoch::Current => Ok(group_id),
                TokenEpoch::Previous => Err(refuse),
            },
            GroupSender::Agent { group_id, .. } => group_id.ok_or(refuse),
        }
    }
}

impl FromRequestParts<AppState> for GroupSender {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, app: &AppState) -> Result<Self, ApiError> {
        // A token without a group proves nothing: where the path names none,
        // the `Flare-Group` header does.
        let group_id = match path_group_id(parts).await {
            Some(text) => homed_here(&text, app)?,
            None => named_group(&parts.headers, app)?,
        };
        // An agent of the peer that signed, whose token and rate that peer
        // checked: whether it is still in the group is this cell's to say,
        // by its own rows (A1).
        if let Some(agent) = parts.extensions.get::<ForwardedAgent>().cloned() {
            service::agents::offered(app)?;
            let (refs, from, agent_id) =
                (agent.member_refs, agent.from, agent.agent_id.to_string());
            let member = app
                .store
                .group_has_member_from(group_id.clone(), refs, from, agent_id);
            if !member.await? {
                return Err(ApiError::Forbidden(refusal::AGENT_NOT_FOR_GROUP));
            }
            let (agent_id, group_id) = (agent.agent_id, Some(group_id));
            return Ok(GroupSender::Agent { agent_id, group_id });
        }
        // By the token's whole shape: a delivery token is 43 characters of
        // base64url, which can begin with `flare_`, and none has 66.
        let agent = bearer(&parts.headers).filter(|text| split_agent_token(text).is_some());
        if let Some(bearer) = agent {
            let agent_id = service::agents::authorize(app, bearer, Some(&group_id)).await?;
            let group_id = Some(group_id);
            return Ok(GroupSender::Agent { agent_id, group_id });
        }
        let (epoch, _) = member(&parts.headers, app, &group_id).await?;
        Ok(GroupSender::Member { group_id, epoch })
    }
}

/// The group a token names on a route whose path has none: the one
/// `Flare-Group` header, when this cell is that group's home. Every failure
/// is the token's one refusal.
fn named_group(headers: &HeaderMap, app: &AppState) -> Result<GroupId, ApiError> {
    let refuse = ApiError::Unauthorized(refusal::DELIVERY_TOKEN);
    let mut values = headers.get_all("flare-group").iter();
    let value = values.next().filter(|_| values.next().is_none());
    let text = value.and_then(|value| value.to_str().ok()).ok_or(refuse)?;
    let group_id: GroupId = text.parse().map_err(|_| refuse)?;
    if group_id.is_local(&app.config) {
        Ok(group_id)
    } else {
        Err(refuse)
    }
}

/// Who reads a blob: a holder of its group's token or of an agent's token
/// for the group, a device by its own signature, whose member row the read
/// checks (D12). No bearer is read on the signature's path and no
/// signature on the token's. A forwarded request carries the forwarding
/// cell's signature whatever proved it there, so it is read by its
/// statement: a device the peer stated, or else a token (C8).
pub enum BlobReader {
    Token(GroupSender),
    Device(Caller),
}

impl FromRequestParts<AppState> for BlobReader {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, app: &AppState) -> Result<Self, ApiError> {
        let forwarded = parts.extensions.get::<Forwarded>().is_some();
        let device = if forwarded {
            parts.extensions.get::<ForwardedAuth>().is_some()
        } else {
            parts.headers.contains_key(SIGNATURE_INPUT)
        };
        if device {
            let device = Caller::from_request_parts(parts, app).await?;
            return Ok(BlobReader::Device(device));
        }
        let sender = GroupSender::from_request_parts(parts, app).await?;
        Ok(BlobReader::Token(sender))
    }
}

/// The `group_id` of the request's path, when its route has one.
async fn path_group_id(parts: &mut Parts) -> Option<String> {
    let params = RawPathParams::from_request_parts(parts, &()).await.ok()?;
    let named = params.iter().find(|(name, _)| *name == "group_id");
    named.map(|(_, value)| value.to_owned())
}

/// The group a path names, when this cell is its home. A group whose home
/// is another cell is not this cell's to answer for, and neither is a text
/// that names no group.
fn homed_here(text: &str, app: &AppState) -> Result<GroupId, ApiError> {
    let elsewhere = ApiError::NotFound(refusal::GROUP);
    let group_id: GroupId = text.parse().map_err(|_| elsewhere)?;
    if group_id.is_local(&app.config) {
        Ok(group_id)
    } else {
        Err(elsewhere)
    }
}

/// Whether the request's bearer is the group's delivery token, for which
/// epoch, and the epoch the group is at. One answer for every failure: a
/// missing or malformed header, a group the cell does not have and a token
/// that is neither hash's are the same 401.
async fn member(
    headers: &HeaderMap,
    app: &AppState,
    group_id: &GroupId,
) -> Result<(TokenEpoch, u64), ApiError> {
    let refuse = ApiError::Unauthorized(refusal::DELIVERY_TOKEN);
    let token = bearer(headers).and_then(unb64);
    let token: [u8; 32] = token
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or(refuse)?;
    // Hashed before the lookup, whatever it finds: how long the answer
    // takes must not say whether the group exists (K4).
    let hash = sha256(&token);
    let group = app.store.group_get(group_id.clone()).await?;
    let current = group.as_ref().map(|group| group.token_hash);
    let previous = group.as_ref().and_then(|group| group.prev_token_hash);
    let at = group.map_or(0, |group| group.epoch);
    // Always both, each against a stand-in when there is nothing to
    // compare with, so the time does not say which one matched.
    let is_current = ct_eq(&hash, &current.unwrap_or_default());
    let is_previous = ct_eq(&hash, &previous.unwrap_or_default());
    if current.is_some() && is_current {
        Ok((TokenEpoch::Current, at))
    } else if previous.is_some() && is_previous {
        Ok((TokenEpoch::Previous, at))
    } else {
        Err(refuse)
    }
}
