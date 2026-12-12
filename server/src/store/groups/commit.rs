//! A group's commit, applied (docs/guidelines/delivery.md D15, D16, D20;
//! cells.md C9): the epoch checked and bumped, the commit and its welcomes
//! queued, members joining and leaving and the token rolled, in the
//! caller's transaction, or none of it.

use rusqlite::{OptionalExtension, Transaction, params};

use super::members::{deliver_tx, insert_member_tx, member_exists_tx, resolve_ref_tx};
use super::{CommitInput, MAX_MEMBERS};
use crate::api::delivery::cells::NoticeKind;
use crate::api::delivery::mailbox::ItemKind;
use crate::refusal;
use crate::store::enforcement::mailbox_suspended;
use crate::store::keys::use_for_welcome_tx;
use crate::store::mailbox::enqueue_tx;
use crate::store::outbox::{Room, by_host, hand_off_tx, notice_tx};
use crate::store::{StoreError, StoreResult};

/// An epoch read from a row. This program never writes a negative one.
pub(super) fn epoch_from(epoch: i64) -> rusqlite::Result<u64> {
    u64::try_from(epoch).map_err(|_| rusqlite::Error::InvalidQuery)
}

fn epoch_tx(tx: &Transaction<'_>, group_id: &str) -> StoreResult<Option<u64>> {
    let sql = "SELECT epoch FROM groups WHERE group_id = ?1";
    let epoch: Option<i64> = tx.query_row(sql, [group_id], |row| row.get(0)).optional()?;
    Ok(epoch.map(epoch_from).transpose()?)
}

/// The commit itself (D15): everything `group_commit` does when the key has
/// no answer yet. The order is the contract. A member this commit removes
/// still receives it; one it welcomes receives the welcome and not the
/// commit. What is for members on other cells enters the outbox in the
/// same order (C9). `woken` takes every local mailbox something was queued
/// in.
pub(super) fn commit_tx(
    tx: &Transaction<'_>,
    input: &CommitInput,
    now: i64,
    room: &mut Room,
    woken: &mut Vec<i64>,
) -> StoreResult<(u16, Vec<u8>)> {
    let group = input.group_id.to_string();
    let epoch = append_tx(tx, room, (&group, input.epoch), &input.commit, now, woken)?;
    for (references, welcome) in &input.welcomes {
        // The mailboxes this welcome is already queued in: a device named
        // by two references reads it once.
        let mut reached: Vec<i64> = Vec::new();
        for reference in references {
            let found = resolve_ref_tx(tx, reference)?;
            let (mailbox, device_id, is_agent) = found.ok_or(StoreError::NotFound)?;
            if member_exists_tx(tx, &group, reference)? {
                return Err(StoreError::NotFound);
            }
            if !use_for_welcome_tx(tx, reference)? {
                return Err(StoreError::NotFound);
            }
            let agent_id = is_agent.then_some(device_id.as_str());
            insert_member_tx(tx, &group, reference, Some(mailbox), agent_id, None)?;
            // A suspended account's device is a member, sent nothing.
            if reached.contains(&mailbox) || mailbox_suspended(tx, mailbox)? {
                continue;
            }
            let kind = ItemKind::Welcome;
            enqueue_tx(tx, mailbox, kind, Some(&group), welcome, now)?;
            reached.push(mailbox);
        }
        woken.extend(reached);
    }
    // A reference on a peer is that peer's to resolve: here it is a member
    // row with the peer's host, and the welcome is handed off once.
    for (host, references, welcome) in &input.handed {
        for reference in references {
            if member_exists_tx(tx, &group, reference)? {
                return Err(StoreError::NotFound);
            }
            insert_member_tx(tx, &group, reference, None, None, Some(host))?;
        }
        let welcome = (ItemKind::Welcome, &welcome[..]);
        hand_off_tx(tx, room, (host, &group), references, welcome, now)?;
    }
    // A removal names a member, or the commit is refused: a member the
    // server did not drop would still receive the group. A member on
    // another cell that has not left is released there.
    let sql = "DELETE FROM group_members WHERE group_id = ?1 AND member_ref = ?2 \
               RETURNING cell_host, left_at";
    let mut delete = tx.prepare(sql)?;
    let mut released = Vec::new();
    for reference in &input.removed {
        let row = delete.query_row([&group, reference], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<i64>>(1)?,
            ))
        });
        let (host, left_at) = row.optional()?.ok_or(StoreError::NotFound)?;
        if let (Some(host), None) = (host, left_at) {
            released.push((reference.clone(), host));
        }
    }
    for (host, refs) in by_host(released) {
        notice_tx(tx, room, (&host, &group), NoticeKind::Left, refs, now)?;
    }
    roll_tx(tx, &group, epoch, &input.next_token_hash)
}

/// A commit's start, a member's or an external joiner's: the group is at
/// `epoch` (`Gone` when there is no group, `Conflict` when it moved on),
/// and the commit is queued for every member, here and on other cells.
/// Returns the epoch it ends.
pub(super) fn append_tx(
    tx: &Transaction<'_>,
    room: &mut Room,
    (group, epoch): (&str, u64),
    commit: &[u8],
    now: i64,
    woken: &mut Vec<i64>,
) -> StoreResult<u64> {
    let current = epoch_tx(tx, group)?.ok_or(StoreError::Gone)?;
    if current != epoch {
        return Err(StoreError::Conflict);
    }
    woken.extend(deliver_tx(tx, room, group, ItemKind::Commit, commit, now)?);
    Ok(epoch)
}

/// A commit's end, once its members joined and left: the rules on who
/// remains, the epoch moved on and the token rolled, and the answer.
pub(super) fn roll_tx(
    tx: &Transaction<'_>,
    group: &str,
    epoch: u64,
    next_token_hash: &[u8; 32],
) -> StoreResult<(u16, Vec<u8>)> {
    // A revoked agent still holds the group's delivery token; the epoch
    // moves on only with a commit that removes it, whether its cell is
    // this one or reported it (agents.md A4).
    let sql = "SELECT EXISTS (SELECT 1 FROM group_members m \
               LEFT JOIN agents a ON a.agent_id = m.agent_id \
               WHERE m.group_id = ?1 \
               AND (a.revoked_at IS NOT NULL OR m.agent_revoked_at IS NOT NULL))";
    if tx.query_row(sql, [group], |row| row.get(0))? {
        return Err(StoreError::Refused(refusal::REVOKED_AGENT_IN_GROUP));
    }
    // Counted once the commit's joins and leaves are in (D20).
    let sql = "SELECT COUNT(*) FROM group_members WHERE group_id = ?1";
    let members: i64 = tx.query_row(sql, [group], |row| row.get(0))?;
    if members > MAX_MEMBERS {
        return Err(StoreError::Full);
    }
    // Two hashes are kept and no more (D16): the one before the previous
    // is overwritten here.
    let sql = "UPDATE groups SET epoch = epoch + 1, prev_token_hash = token_hash, \
               token_hash = ?1 WHERE group_id = ?2";
    tx.execute(sql, params![next_token_hash, group])?;
    let answer = serde_json::json!({ "group_id": group, "epoch": epoch + 1 });
    let body = serde_json::to_vec(&answer).map_err(|_| StoreError::Task)?;
    Ok((200, body))
}
