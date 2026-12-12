//! Apply local evidence with the same transaction as the accepted commit
//! or Welcome. The observed clock is local; no peer time can make a leaf
//! quiet or extend its deadline (ARCHITECTURE.md §8; delivery.md D2).

use std::collections::{BTreeSet, HashSet};

use openmls::prelude::MlsGroup;
use rusqlite::Connection;

use crate::mls::{self, CommitLeaves};
use crate::store::{StoreError, leaves};

pub(crate) fn welcome(
    conn: &Connection,
    chat: &str,
    group: &MlsGroup,
    now: u64,
) -> Result<(), StoreError> {
    observe_welcome(conn, chat, group, now, false)
}

pub(crate) fn own_welcome(
    conn: &Connection,
    chat: &str,
    group: &MlsGroup,
    now: u64,
    snapshot: Option<&BTreeSet<[u8; 32]>>,
) -> Result<(), StoreError> {
    observe_welcome(conn, chat, group, now, true)?;
    leaves::set_snapshot_verified(conn, snapshot.is_some())?;
    if let Some(snapshot) = snapshot {
        for key in snapshot {
            leaves::quiet_put(conn, key, "quiet", now)?;
        }
    }
    Ok(())
}

fn observe_welcome(
    conn: &Connection,
    chat: &str,
    group: &MlsGroup,
    now: u64,
    internal: bool,
) -> Result<(), StoreError> {
    let current = mls::members(group)
        .map(|member| member.map(|(_, leaf)| leaf.subject_key))
        .collect::<Result<HashSet<_>, _>>()
        .map_err(|_| StoreError::Db)?;
    // This snapshot cannot show whether a present leaf was removed and
    // readmitted in missed epochs. Observe it anew, and forget absent leaves.
    let mut recorded =
        conn.prepare_cached("SELECT leaf_key FROM leaf_commits WHERE chat_id = ?1")?;
    let mut absent = Vec::new();
    for key in recorded.query_map([chat], |row| row.get::<_, [u8; 32]>(0))? {
        let key = key?;
        if !current.contains(&key) {
            absent.push(key);
        }
    }
    for key in absent {
        leaves::forget(conn, chat, &key)?;
        if internal {
            leaves::quiet_put(conn, &key, "quiet", now)?;
        }
    }
    for key in current {
        leaves::touch(conn, chat, &key, now)?;
        if internal {
            // This newer, bound snapshot includes only leaves still admitted
            // to the own group. Tombstones are independent of quiet holds.
            leaves::quiet_delete(conn, &key)?;
        }
    }
    Ok(())
}

pub(crate) fn accepted(
    conn: &Connection,
    chat: &str,
    internal: bool,
    evidence: &CommitLeaves,
    now: u64,
) -> Result<bool, StoreError> {
    // Remove first: an Add can reuse a tree index. Only the ordered Add
    // to the own group can clear a device's quiet state.
    // An ordinary chat can settle the last leaf of a confirmed revocation.
    // Check before forgetting it; devices() resolves the remaining groups.
    let mut devices_changed =
        !internal && !evidence.removed.is_empty() && leaves::has_revoked_leaf(conn, chat)?;
    for key in &evidence.removed {
        leaves::forget(conn, chat, key)?;
        if internal {
            leaves::quiet_put(conn, key, "quiet", now)?;
            devices_changed = true;
        }
    }
    if !evidence.removed.contains(&evidence.committer) {
        leaves::touch(conn, chat, &evidence.committer, now)?;
    }
    for key in &evidence.added {
        leaves::touch(conn, chat, key, now)?;
        if internal {
            devices_changed |= leaves::quiet_delete(conn, key)?;
        }
    }
    Ok(devices_changed)
}
