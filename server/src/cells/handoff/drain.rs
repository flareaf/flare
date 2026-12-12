//! Delivering the outbox (docs/guidelines/cells.md C9, C10; delivery.md D1, D3).
//!
//! One long-lived task per peer, spawned by `run` from the peers file and
//! woken by its own `Notify` or a tick: no task waits on another peer. One
//! group's rows for a peer are delivered in order, a commit never ahead of
//! the message before it; groups do not wait on each other. A peer's task
//! has the heads of up to `IN_FLIGHT` groups in flight at once, the groups
//! it served longest ago first and then the oldest heads, so one busy group
//! does not starve another. `drain_once` is the same work done once, for
//! `settle` and the tests.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use tokio::task::{Id, JoinSet};

use super::{REFUSED_FOR_GOOD, SET_ASIDE_AFTER_SECS, retry_at};
use crate::api::delivery::cells::{Handoff, HandoffReceipt};
use crate::api::delivery::mailbox::ItemKind;
use crate::cells::peers::read_capped;
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use crate::store::outbox::OutboxRow;

/// How many groups' heads one peer has in flight at once.
pub const IN_FLIGHT: usize = 16;
/// How often a peer's task looks for rows that came due, without a kick.
const EVERY: Duration = Duration::from_secs(1);
const PATH: &str = "/v1/cells/handoffs";

/// What became of one row.
enum Tried {
    Delivered,
    SetAside,
    /// Kept for a later attempt.
    Kept,
}

/// The peers' tasks, until the server stops: dropping them aborts each. A
/// row in flight then is sent again later: a row is deleted only after its
/// 202, and a hand-off sent twice is applied once.
pub async fn run(app: AppState) {
    let mut peers = JoinSet::new();
    for host in app.peers.hosts() {
        peers.spawn(peer(app.clone(), host.to_owned()));
    }
    app.closing.begun().await;
}

/// One peer's task: keeps up to `IN_FLIGHT` heads in flight, each of
/// another group, and looks again when one ends, on a kick, or every
/// second.
async fn peer(app: AppState, host: String) {
    let kicks = Arc::clone(&app.outbox_kick);
    let Some(wake) = kicks.get(&host) else {
        return;
    };
    let mut flying: JoinSet<ApiResult<Tried>> = JoinSet::new();
    // The group of each row in flight: a group has one at a time.
    let mut groups: HashMap<Id, String> = HashMap::new();
    let (mut turns, mut turn) = (HashMap::new(), 0u64);
    loop {
        let room = IN_FLIGHT - groups.len();
        if room > 0 {
            match next_rows(&app, &host, &groups, &mut turns, room).await {
                Ok(rows) => {
                    for row in rows {
                        turn += 1;
                        turns.insert(row.group_id.clone(), turn);
                        let group = row.group_id.clone();
                        let id = flying.spawn(try_row(app.clone(), row)).id();
                        groups.insert(id, group);
                    }
                }
                Err(_) => failed(&host),
            }
        }
        tokio::select! {
            Some(joined) = flying.join_next_with_id(), if !flying.is_empty() => {
                let id = match joined {
                    Ok((id, tried)) => {
                        if tried.is_err() {
                            failed(&host);
                        }
                        id
                    }
                    Err(error) => {
                        failed(&host);
                        error.id()
                    }
                };
                groups.remove(&id);
            }
            () = wake.notified() => {}
            () = tokio::time::sleep(EVERY) => {}
        }
    }
}

fn failed(cell: &str) {
    tracing::error!(code = "handoff_failed", cell, "outbox");
}

/// Up to `room` of `host`'s due heads, none of a group in `flying`: those
/// of the groups served longest ago first (never is longest), then the
/// oldest. `turns` forgets the groups that have no row left.
async fn next_rows(
    app: &AppState,
    host: &str,
    flying: &HashMap<Id, String>,
    turns: &mut HashMap<String, u64>,
    room: usize,
) -> ApiResult<Vec<OutboxRow>> {
    let due = app.store.outbox_heads(host.to_owned(), app.clock.unix());
    let mut due: Vec<(i64, String)> = due.await?;
    let busy: HashSet<&String> = flying.values().collect();
    let named: HashSet<&String> = due.iter().map(|(_, group)| group).collect();
    turns.retain(|group, _| named.contains(group) || busy.contains(group));
    due.retain(|(_, group)| !busy.contains(group));
    due.sort_by_key(|(id, group)| (turns.get(group).copied().unwrap_or(0), *id));
    let ids = due.into_iter().take(room).map(|(id, _)| id).collect();
    Ok(app.store.outbox_rows(ids).await?)
}

/// Delivers what is due, every peer at once and each as its task would,
/// and returns how many rows were delivered. A group whose head is kept is
/// not tried again in the same call.
pub async fn drain_once(app: &AppState) -> ApiResult<u64> {
    let mut hosts = JoinSet::new();
    for host in app.store.outbox_hosts().await? {
        hosts.spawn(drain_host(app.clone(), host));
    }
    let (mut delivered, mut failed) = (0, None);
    while let Some(joined) = hosts.join_next().await {
        match joined {
            Ok(Ok(count)) => delivered += count,
            Ok(Err(error)) => failed = Some(error),
            Err(_) => failed = Some(ApiError::Internal("a task did not finish")),
        }
    }
    failed.map_or(Ok(delivered), Err)
}

async fn drain_host(app: AppState, host: String) -> ApiResult<u64> {
    let (mut delivered, mut kept) = (0, HashSet::new());
    loop {
        let due = app.store.outbox_heads(host.clone(), app.clock.unix());
        let due = due.await?.into_iter();
        let due = due
            .filter(|(_, group)| !kept.contains(group))
            .take(IN_FLIGHT);
        let ids: Vec<i64> = due.map(|(id, _)| id).collect();
        if ids.is_empty() {
            return Ok(delivered);
        }
        let mut tries = JoinSet::new();
        for row in app.store.outbox_rows(ids).await? {
            let group = row.group_id.clone();
            let tried = try_row(app.clone(), row);
            tries.spawn(async move { (group, tried.await) });
        }
        while let Some(joined) = tries.join_next().await {
            let (group, tried) = joined.map_err(|_| ApiError::Internal("a task did not finish"))?;
            match tried? {
                Tried::Delivered => delivered += 1,
                Tried::SetAside => {}
                Tried::Kept => {
                    kept.insert(group);
                }
            }
        }
    }
}

/// The references a row's welcome items name: empty for a row with none.
fn welcomed(body: &[u8]) -> Vec<String> {
    let Ok(handoff) = serde_json::from_slice::<Handoff>(body) else {
        return Vec::new();
    };
    let welcomes = handoff.items.into_iter();
    let welcomes = welcomes.filter(|item| item.kind == ItemKind::Welcome);
    welcomes.flat_map(|item| item.member_refs).collect()
}

async fn try_row(app: AppState, row: OutboxRow) -> ApiResult<Tried> {
    let now = app.clock.unix();
    let attempt = row.attempts.saturating_add(1);
    let welcomed = welcomed(&row.body);
    // No peer answers for it any more: nothing could ever deliver it.
    if app.peers.get(&row.peer_host).is_none() {
        return set_aside(&app, row, welcomed, attempt, now).await;
    }
    let mut headers = HeaderMap::new();
    let json = HeaderValue::from_static("application/json");
    headers.insert(header::CONTENT_TYPE, json);
    let key = HeaderValue::from_str(&row.key).map_err(|_| ApiError::Internal("outbox key"))?;
    headers.insert("idempotency-key", key);
    let body = Bytes::from(row.body.clone());
    let sent = app
        .peer_client
        .send(&row.peer_host, Method::POST, PATH, headers, body)
        .await;
    let answer = sent.ok();
    let status = answer.as_ref().map(reqwest::Response::status);
    let mut unread = false;
    if let Some(answer) = answer.filter(|_| status == Some(StatusCode::ACCEPTED)) {
        let read = read_capped(answer, crate::MAX_BODY).await.ok();
        let receipt = read.and_then(|bytes| serde_json::from_slice::<HandoffReceipt>(&bytes).ok());
        // A welcome's receipt is what names its members: one that cannot
        // be read is asked again, and a replay answers it.
        if receipt.is_some() || welcomed.is_empty() {
            let members = receipt.map_or_else(Vec::new, |receipt| receipt.members);
            if !members.is_empty() || !welcomed.is_empty() {
                let pairs = members.into_iter().map(|m| (m.member_ref, m.device_id));
                let (group, host) = (row.group_id.clone(), row.peer_host.clone());
                let reported =
                    app.store
                        .members_reported(group, host, pairs.collect(), welcomed, now);
                reported.await?;
            }
            app.store.outbox_done(row.id).await?;
            return Ok(Tried::Delivered);
        }
        unread = true;
    }
    let cell = row.peer_host.as_str();
    let for_good =
        unread || status.is_some_and(|status| REFUSED_FOR_GOOD.contains(&status.as_u16()));
    let refused_at = for_good.then_some(now);
    let next_at = retry_at(row.attempts, now);
    let since = app.store.outbox_retry(row.id, attempt, next_at, refused_at);
    if since
        .await?
        .is_some_and(|since| now - since >= SET_ASIDE_AFTER_SECS)
    {
        return set_aside(&app, row, welcomed, attempt, now).await;
    }
    tracing::warn!(code = "handoff_retry", cell, attempt, "outbox");
    Ok(Tried::Kept)
}

/// Deletes the row, and with it the members its welcome named: no welcome
/// reached them (C10).
async fn set_aside(
    app: &AppState,
    row: OutboxRow,
    welcomed: Vec<String>,
    attempt: u32,
    now: i64,
) -> ApiResult<Tried> {
    if !welcomed.is_empty() {
        let (group, host) = (row.group_id, row.peer_host.clone());
        let left = app
            .store
            .members_reported(group, host, Vec::new(), welcomed, now);
        left.await?;
    }
    app.store.outbox_done(row.id).await?;
    let cell = row.peer_host.as_str();
    tracing::warn!(code = "handoff_set_aside", cell, attempt, "outbox");
    Ok(Tried::SetAside)
}
