//! Link windows (docs/guidelines/keys.md K8; docs/guidelines/delivery.md
//! D5): a new device opens a window and waits on it; a person's signed-in
//! device leaves one sealed offer there. The id is the only capability, so
//! an unknown id and a malformed one are the same answer, and a wait is
//! held on `app.windows` until the offer, the window's end or the stop.

use std::time::Duration;

use crate::address::WindowId;
use crate::api::delivery::devices::{LinkState, LinkWindow};
use crate::api::wire::rfc3339;
use crate::auth::tokens::{b64, unb64};
use crate::error::{ApiError, ApiResult};
use crate::refusal;
use crate::service::mailbox::uninterrupted;
use crate::state::AppState;
use crate::store::windows::OfferOutcome;

/// How long a window is open.
pub const WINDOW_SECONDS: i64 = 600;
/// The most a sealed offer may hold.
pub const MAX_SEALED_BYTES: usize = 4096;

fn missing() -> ApiError {
    ApiError::NotFound(refusal::NO_SUCH_WINDOW)
}

/// The id, if it parses and is this cell's (C2): a cell looks up only its
/// own windows.
fn local(app: &AppState, id: &str) -> ApiResult<WindowId> {
    let id: WindowId = id.parse().map_err(|_| missing())?;
    if !id.is_local(&app.config) {
        return Err(missing());
    }
    Ok(id)
}

/// Opens a window, waiting for ten minutes.
pub async fn open(app: &AppState) -> ApiResult<LinkWindow> {
    let id = WindowId::new(&app.config.cell_host).map_err(|_| ApiError::Internal("window id"))?;
    let expires_at = app.clock.unix() + WINDOW_SECONDS;
    app.store.window_open(id.clone(), expires_at).await?;
    Ok(LinkWindow {
        window_id: id.to_string(),
        expires_at: rfc3339(expires_at)?,
        state: LinkState::Waiting,
        sealed: None,
    })
}

/// The window as it stands at the clock's time, and when it ends in unix
/// seconds. An ended window is `expired` and shows no offer.
async fn view(app: &AppState, id: &WindowId) -> ApiResult<(LinkWindow, i64)> {
    let row = app
        .store
        .window_get(id.clone())
        .await?
        .ok_or_else(missing)?;
    let ended = row.expires_at <= app.clock.unix();
    let (state, sealed) = match (ended, row.offered) {
        (true, _) => (LinkState::Expired, None),
        (false, true) => (LinkState::Offered, row.sealed.as_deref().map(b64)),
        (false, false) => (LinkState::Waiting, None),
    };
    let window = LinkWindow {
        window_id: id.to_string(),
        expires_at: rfc3339(row.expires_at)?,
        state,
        sealed,
    };
    Ok((window, row.expires_at))
}

/// The window, held for up to `limit` while it waits: until an offer, the
/// window's end or the server's stop, whichever comes first.
pub async fn wait(app: &AppState, id: &str, limit: Duration) -> ApiResult<LinkWindow> {
    let id = local(app, id)?;
    // A place on the window, and its wake-up taken before the read (D5):
    // an offer left while this reads still ends the wait below.
    let parked = app.windows.park(id.to_string());
    let woken = parked.woken();
    let (first, expires_at) = view(app, &id).await?;
    if !matches!(first.state, LinkState::Waiting) || limit.is_zero() {
        return Ok(first);
    }
    let left = Duration::from_secs(u64::try_from(expires_at - app.clock.unix()).unwrap_or(0));
    tokio::select! {
        () = woken => {}
        () = tokio::time::sleep(limit.min(left)) => {}
        () = app.closing.begun() => {}
    }
    // Always answer from the store: a wake is a hint to look again.
    Ok(view(app, &id).await?.0)
}

/// Leaves `sealed` as the window's one offer and wakes whoever waits on it.
pub async fn offer(app: &AppState, id: &str, sealed: &str) -> ApiResult<()> {
    let id = local(app, id)?;
    let sealed = unb64(sealed)
        .filter(|bytes| !bytes.is_empty() && bytes.len() <= MAX_SEALED_BYTES)
        .ok_or(ApiError::Unprocessable(refusal::SEALED_INVALID))?;
    // The write and its wake are one piece: a device that hangs up after
    // the commit must not leave the new device waiting out its wait.
    let app = app.clone();
    uninterrupted(async move {
        let key = id.to_string();
        match app.store.window_offer(id, sealed, app.clock.unix()).await? {
            OfferOutcome::Stored => {
                app.windows.notify(&key);
                Ok(())
            }
            OfferOutcome::Unknown => Err(missing()),
            OfferOutcome::Expired => Err(ApiError::Gone(refusal::WINDOW_ENDED)),
            OfferOutcome::AlreadyOffered => Err(ApiError::Conflict(refusal::ALREADY_OFFERED)),
        }
    })
    .await
}
