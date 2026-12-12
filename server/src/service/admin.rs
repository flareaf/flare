//! The operator's enforcement on the cell (docs/guidelines/agents.md A4;
//! docs/guidelines/keys.md K1, K7; docs/guidelines/delivery.md D9): what
//! `flare-server admin` does, on the database the settings name. An account
//! is named by its identity key in base64url or by `@handle`, as this cell
//! holds the handle. Suspending refuses the account's signatures and its
//! agents' tokens with `account_suspended` and stops delivery to its
//! devices; removing a handle frees it with a tombstone leaf and holds it
//! for nobody for 30 days; revoking an agent is its sponsor's revocation.
//! Run beside a serving process, a write waits for its writer (WAL); that
//! process wakes no stream for it, and a revocation's notices to other
//! cells leave with the outbox's next pass. Each answers one line of text.

use std::fmt;

use crate::address::AgentId;
use crate::auth::tokens::unb64;
use crate::service::handles::valid;
use crate::state::AppState;
use crate::store::StoreError;

/// Why an admin command did nothing.
#[derive(Debug)]
pub enum AdminError {
    /// The argument names nothing this command takes.
    Usage(&'static str),
    /// It names nothing on this cell.
    NotFound(&'static str),
    Store(StoreError),
}

impl fmt::Display for AdminError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AdminError::Usage(what) | AdminError::NotFound(what) => f.write_str(what),
            AdminError::Store(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for AdminError {}

impl From<StoreError> for AdminError {
    fn from(error: StoreError) -> AdminError {
        AdminError::Store(error)
    }
}

/// The handle `@handle` names, if it is one.
fn handle_of(target: &str) -> Option<&str> {
    target.strip_prefix('@').filter(|handle| valid(handle))
}

/// The identity key `target` names: base64url of 32 bytes, or `@handle`
/// as this cell holds it.
pub async fn account_of(app: &AppState, target: &str) -> Result<[u8; 32], AdminError> {
    if let Some(handle) = handle_of(target) {
        let holder = app.store.handle_holder(handle.to_owned()).await?;
        return holder.ok_or(AdminError::NotFound(
            "nobody holds this handle on this cell",
        ));
    }
    let key = unb64(target).and_then(|bytes| <[u8; 32]>::try_from(bytes).ok());
    key.ok_or(AdminError::Usage(
        "name an identity key (base64url, 32 bytes) or @handle",
    ))
}

/// `admin suspend <identity-key|@handle>`.
pub async fn suspend(app: &AppState, target: &str) -> Result<&'static str, AdminError> {
    let key = account_of(app, target).await?;
    match app.store.account_suspend(key, app.clock.unix()).await {
        Ok(true) => Ok("suspended"),
        Ok(false) => Ok("already suspended"),
        Err(StoreError::NotFound) => Err(AdminError::NotFound("no account on this cell")),
        Err(error) => Err(error.into()),
    }
}

/// `admin unsuspend <identity-key|@handle>`.
pub async fn unsuspend(app: &AppState, target: &str) -> Result<&'static str, AdminError> {
    let key = account_of(app, target).await?;
    let lifted = app.store.account_unsuspend(key).await?;
    Ok(if lifted {
        "unsuspended"
    } else {
        "not suspended"
    })
}

/// `admin remove-handle <@handle>`.
pub async fn remove_handle(app: &AppState, target: &str) -> Result<&'static str, AdminError> {
    let handle = handle_of(target).ok_or(AdminError::Usage("name the handle as @handle"))?;
    let now = app.clock.unix();
    if app.store.handle_withdraw(handle.to_owned(), now).await? {
        Ok("removed")
    } else {
        Err(AdminError::NotFound(
            "nobody holds this handle on this cell",
        ))
    }
}

/// `admin revoke-agent <agent-id>`.
pub async fn revoke_agent(app: &AppState, target: &str) -> Result<&'static str, AdminError> {
    let agent_id: AgentId = target
        .parse()
        .map_err(|_| AdminError::Usage("name an agent id"))?;
    match app
        .store
        .agent_revoke_operator(agent_id, app.clock.unix())
        .await
    {
        Ok(Some(_)) => Ok("revoked"),
        Ok(None) => Ok("already revoked"),
        Err(StoreError::NotFound) => Err(AdminError::NotFound("no such agent on this cell")),
        Err(error) => Err(error.into()),
    }
}
