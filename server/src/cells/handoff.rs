//! Hand-off between cells (docs/guidelines/cells.md C9-C11; delivery.md D1, D3).
//!
//! Sending: what a send or a commit accepted for members on a peer waits in
//! the outbox, and `drain` delivers it, one task per peer so a peer that is
//! slow to fail holds back no other, and one group's rows in order, so a
//! commit never overtakes the message before it. Receiving: a peer's
//! hand-off is queued once per key, only within what the signer holds.

mod drain;

use time::OffsetDateTime;

pub use self::drain::{IN_FLIGHT, drain_once, run};
use crate::address::GroupId;
use crate::api::delivery::cells::{HandedMember, Handoff, HandoffReceipt, NoticeKind};
use crate::api::delivery::mailbox::ItemKind;
use crate::auth::extract::PeerCell;
use crate::auth::tokens::unb64;
use crate::error::{ApiError, ApiResult};
use crate::refusal;
use crate::service::mailbox::{arrived, uninterrupted};
use crate::state::AppState;
use crate::store::outbox::{Applied, Carried};

/// The largest item a hand-off carries: its ciphertext in base64url, four
/// characters for every three bytes, inside at most 1024 bytes of JSON (the
/// keys, the kind, a group id and one reference), within `MAX_BODY`. A
/// larger one would make a row that could never leave.
pub const MAX_ITEM_BYTES: usize = (crate::MAX_BODY - 1024) / 4 * 3;
/// The answers that cannot become a 202 later: `cell_handoff`'s own
/// refusals of the row. A 400 or a 404 may be a peer of another version,
/// and is tried again.
pub const REFUSED_FOR_GOOD: [u16; 2] = [413, 422];
/// How long the head of a group's rows for a peer may be refused for good
/// before it is set aside and the rows behind it are delivered (C10).
pub const SET_ASIDE_AFTER_SECS: i64 = 3600;
/// How old the oldest row may be before the monitor names `outbox`.
pub const OUTBOX_LATE_SECS: i64 = 600;

/// When a row tried `attempts` times before is tried again: 1, 2, 4 ...
/// seconds, at most five minutes. Never given up for its count: only the
/// head of a group's rows is tried, so the rows behind it have none.
pub fn retry_at(attempts: u32, now: i64) -> i64 {
    now + 2i64.saturating_pow(attempts).min(300)
}

/// Wakes every peer's task: something was put in the outbox.
pub fn kick(app: &AppState) {
    for wake in app.outbox_kick.values() {
        wake.notify_one();
    }
}

/// Deletes the rows that have waited as long as a mailbox item may (D3),
/// but no membership notice: that waits until it lands (C10). The
/// sweeper's `outbox` job.
pub async fn expire(app: &AppState, now: OffsetDateTime) -> ApiResult<u64> {
    let kept = time::Duration::days(i64::from(app.config.mailbox_ttl_days));
    let before = (now - kept).unix_timestamp();
    Ok(app.store.outbox_expire(before).await?)
}

/// Applies a peer's hand-off (C11). Items, and a `left`, for a group homed
/// on the signer; a `left` or an `agent_revoked` for a group homed here.
/// The write and its wakes are one piece of work: a peer that hangs up
/// after the commit must not leave items queued and nobody told. A replay
/// answers the devices its welcomes reached, so a home whose first 202 was
/// lost still learns them.
pub async fn receive(
    app: &AppState,
    from: &PeerCell,
    key: String,
    handoff: Handoff,
) -> ApiResult<HandoffReceipt> {
    let refuse = ApiError::Forbidden(refusal::HANDOFF_GROUP_NOT_OF_SIGNER);
    let group_id: GroupId = handoff.group_id.parse().map_err(|_| refuse)?;
    let by_signer = group_id.address().host().eq_ignore_ascii_case(&from.host);
    let here = group_id.is_local(&app.config);
    let mut welcomed = Vec::new();
    let carried = match handoff.notice {
        Some(notice) => {
            let allowed = match notice.kind {
                NoticeKind::Left => by_signer || here,
                NoticeKind::AgentRevoked => here,
            };
            if !allowed {
                return Err(refuse);
            }
            Carried::Notice(notice.kind, notice.member_refs)
        }
        None if by_signer => {
            let mut items = Vec::with_capacity(handoff.items.len());
            for item in handoff.items {
                let bytes =
                    unb64(&item.ciphertext).ok_or(ApiError::Unprocessable(refusal::CIPHERTEXT))?;
                if item.kind == ItemKind::Welcome {
                    welcomed.extend(item.member_refs.iter().cloned());
                }
                items.push((item.member_refs, item.kind, bytes));
            }
            Carried::Items(items)
        }
        None => return Err(refuse),
    };
    let (app, host, now) = (app.clone(), from.host.clone(), app.clock.unix());
    uninterrupted(async move {
        let group = group_id.to_string();
        let applied = Applied { group_id, carried };
        let done = app.store.handoff_apply(host.clone(), key, applied, now);
        let members = match done.await? {
            Some((mailboxes, dropped, members)) => {
                for mailbox_id in mailboxes {
                    arrived(&app, mailbox_id);
                }
                if dropped > 0 {
                    let cell = host.as_str();
                    tracing::warn!(
                        code = "handoff_unknown_member",
                        cell,
                        count = dropped,
                        "hand-off"
                    );
                }
                members
            }
            None if welcomed.is_empty() => Vec::new(),
            None => app.store.handed_devices(group, welcomed).await?,
        };
        let members = members
            .into_iter()
            .map(|(member_ref, device_id)| HandedMember {
                member_ref,
                device_id,
            });
        Ok(HandoffReceipt {
            members: members.collect(),
        })
    })
    .await
}
