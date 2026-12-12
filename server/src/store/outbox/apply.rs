//! A peer's hand-off, applied once (docs/guidelines/cells.md C11; keys.md K11).
//!
//! A welcome turns a reference into a mailbox once, uses up what let it
//! name it, and remembers it for the group in `handed_members`, because the
//! key package's row is gone after it; every later item finds its mailbox
//! there. A notice marks the home's member rows of the signer, or releases
//! a reference the home no longer delivers to. The work and the answer kept
//! for its key are one transaction.

use rusqlite::{OptionalExtension, Transaction, params};

use crate::address::GroupId;
use crate::api::delivery::cells::NoticeKind;
use crate::api::delivery::mailbox::ItemKind;
use crate::delivery_metrics::DeliveryCount;
use crate::store::enforcement::mailbox_suspended;
use crate::store::groups::resolve_ref_tx;
use crate::store::idempotency::{Replay, once_tx};
use crate::store::keys::use_for_welcome_tx;
use crate::store::mailbox::enqueue_tx;
use crate::store::outbox::{Room, by_host, notice_tx};
use crate::store::{SqliteStore, StoreResult};

/// A hand-off as the store applies it: its group and what it carries.
pub struct Applied {
    pub group_id: GroupId,
    pub carried: Carried,
}

pub enum Carried {
    /// Each item: the references it is for, its kind and its bytes.
    Items(Vec<(Vec<String>, ItemKind, Vec<u8>)>),
    /// One notice about these references.
    Notice(NoticeKind, Vec<String>),
}

/// What one hand-off did: the mailboxes it queued in, how many references
/// reached nothing, and the devices its welcomes reached.
type Done = (Vec<i64>, u64, Vec<(String, String)>);

pub(super) async fn handoff_apply(
    store: &SqliteStore,
    from_host: String,
    key: String,
    handoff: Applied,
    now: i64,
) -> StoreResult<Option<Done>> {
    let applied = store.write_delivery(
        DeliveryCount::Queued,
        |(_, queued): &(Option<Done>, u64)| *queued,
        move |tx| {
            let (mut done, mut queued) = (None, 0);
            let run = |tx: &Transaction<'_>| {
                done = Some(apply_tx(tx, &from_host, &handoff, now, &mut queued)?);
                Ok((202, Vec::new()))
            };
            let scope = format!("handoff:{from_host}");
            Ok(match once_tx(tx, &scope, &key, now, run)? {
                Replay::First(..) => (done, queued),
                Replay::Again(..) => (None, 0),
            })
        },
    );
    Ok(applied.await?.0)
}

fn apply_tx(
    tx: &Transaction<'_>,
    from_host: &str,
    handoff: &Applied,
    now: i64,
    queued: &mut u64,
) -> StoreResult<Done> {
    let group = handoff.group_id.to_string();
    let mut dropped = 0;
    let items = match &handoff.carried {
        Carried::Items(items) => items,
        Carried::Notice(kind, refs) => {
            let home = handoff.group_id.address().host();
            let from_home = home.eq_ignore_ascii_case(from_host);
            for reference in refs {
                if !notice_one_tx(tx, (&group, reference), from_host, *kind, from_home, now)? {
                    dropped += 1;
                }
            }
            return Ok((Vec::new(), dropped, Vec::new()));
        }
    };
    let (mut woken, mut members) = (Vec::new(), Vec::new());
    for (refs, kind, bytes) in items {
        // A device named by two references gets the item once.
        let mut reached: Vec<i64> = Vec::new();
        for reference in refs {
            let mailbox = match kind {
                ItemKind::Welcome => welcomed_tx(tx, &group, reference)?.map(|(id, device)| {
                    members.push((reference.clone(), device));
                    id
                }),
                _ => handed_mailbox_tx(tx, &group, reference)?,
            };
            match mailbox {
                None => dropped += 1,
                Some(id) if !reached.contains(&id) => reached.push(id),
                Some(_) => {}
            }
        }
        // A suspended account's device is sent nothing.
        let mut kept = Vec::with_capacity(reached.len());
        for mailbox in reached {
            if !mailbox_suspended(tx, mailbox)? {
                kept.push(mailbox);
            }
        }
        let reached = kept;
        for mailbox in &reached {
            enqueue_tx(tx, *mailbox, *kind, Some(&group), bytes, now)?;
        }
        *queued += u64::try_from(reached.len()).unwrap_or(u64::MAX);
        woken.extend(reached);
    }
    woken.sort_unstable();
    woken.dedup();
    Ok((woken, dropped, members))
}

/// The mailbox and device a welcome for `reference` reaches, remembered for
/// the group. `None` when the reference does not resolve, or a welcome used
/// it up before (K11).
fn welcomed_tx(
    tx: &Transaction<'_>,
    group: &str,
    reference: &str,
) -> StoreResult<Option<(i64, String)>> {
    let Some((mailbox, device_id, _)) = resolve_ref_tx(tx, reference)? else {
        return Ok(None);
    };
    if !use_for_welcome_tx(tx, reference)? {
        return Ok(None);
    }
    let sql = "INSERT OR REPLACE INTO handed_members (group_id, member_ref, mailbox_id) \
               VALUES (?1, ?2, ?3)";
    tx.execute(sql, params![group, reference, mailbox])?;
    Ok(Some((mailbox, device_id)))
}

/// The mailbox a welcome of the group handed `reference`, while its device
/// is not removed.
fn handed_mailbox_tx(
    tx: &Transaction<'_>,
    group: &str,
    reference: &str,
) -> StoreResult<Option<i64>> {
    let sql = "SELECT h.mailbox_id FROM handed_members h \
               JOIN mailboxes m ON m.mailbox_id = h.mailbox_id \
               JOIN devices d ON d.device_id = m.device_id \
               WHERE h.group_id = ?1 AND h.member_ref = ?2 AND d.removed_at IS NULL";
    let found = tx.query_row(sql, [group, reference], |row| row.get(0));
    Ok(found.optional()?)
}

/// Applies a notice to one reference; false when it names no such row. A
/// `left` from the group's home releases the reference here. From a
/// member's cell, a `left` or an `agent_revoked` marks the home's row of
/// that cell; the first time reported is the one kept.
fn notice_one_tx(
    tx: &Transaction<'_>,
    (group, reference): (&str, &str),
    from_host: &str,
    kind: NoticeKind,
    from_home: bool,
    now: i64,
) -> StoreResult<bool> {
    let sql = match (kind, from_home) {
        (NoticeKind::Left, true) => {
            let sql = "DELETE FROM handed_members WHERE group_id = ?1 AND member_ref = ?2";
            return Ok(tx.execute(sql, [group, reference])? > 0);
        }
        (NoticeKind::Left, false) => {
            "UPDATE group_members SET left_at = COALESCE(left_at, ?3) \
             WHERE group_id = ?1 AND member_ref = ?2 AND cell_host = ?4"
        }
        (NoticeKind::AgentRevoked, _) => {
            "UPDATE group_members SET agent_revoked_at = COALESCE(agent_revoked_at, ?3) \
             WHERE group_id = ?1 AND member_ref = ?2 AND cell_host = ?4"
        }
    };
    Ok(tx.execute(sql, params![group, reference, now, from_host])? > 0)
}

/// One notice of `kind` to the home of each group the device of `device_id`
/// was handed into, with the references it is known by there (C9).
pub(crate) fn notify_homes_tx(
    tx: &Transaction<'_>,
    room: &Room,
    device_id: &str,
    kind: NoticeKind,
    now: i64,
) -> StoreResult<()> {
    let sql = "SELECT h.member_ref, h.group_id FROM handed_members h \
               JOIN mailboxes m ON m.mailbox_id = h.mailbox_id \
               WHERE m.device_id = ?1 ORDER BY h.group_id, h.member_ref";
    let mut statement = tx.prepare(sql)?;
    let rows = statement.query_map([device_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
    let pairs: Vec<(String, String)> = rows.collect::<rusqlite::Result<_>>()?;
    // Grouped by group, which `by_host` does for any second column.
    for (group, refs) in by_host(pairs) {
        let Ok(group_id) = group.parse::<GroupId>() else {
            continue;
        };
        let home = group_id.address().host();
        notice_tx(tx, room, (home, &group), kind, refs, now)?;
    }
    Ok(())
}

/// Forgets every group the device of `device_id` was handed into.
pub(crate) fn release_device_tx(tx: &Transaction<'_>, device_id: &str) -> StoreResult<()> {
    let sql = "DELETE FROM handed_members WHERE mailbox_id IN \
               (SELECT mailbox_id FROM mailboxes WHERE device_id = ?1)";
    tx.execute(sql, [device_id])?;
    Ok(())
}
