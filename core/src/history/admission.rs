//! Only a device that saw the target join can schedule a history offer
//! (ARCHITECTURE.md D12; docs/guidelines/envelopes.md E4).

use openmls::prelude::MlsGroup;
use rusqlite::Connection;
use sha2::{Digest, Sha256};

use crate::mls::CommitLeaves;
use crate::store::{
    StoreError,
    history::{incoming, outgoing},
    leaves,
};

use super::peers;

const DELAY: u64 = 24 * 60 * 60;
const JITTER: u64 = 10 * 60;

pub(crate) fn waiting(conn: &Connection, now: u64) -> Result<(), StoreError> {
    incoming::waiting(conn, now.saturating_add(DELAY))
}

pub(crate) fn accepted(
    conn: &Connection,
    group: &MlsGroup,
    evidence: &CommitLeaves,
    this_leaf: &[u8; 32],
    now: u64,
) -> Result<(), StoreError> {
    for removed in &evidence.removed {
        outgoing::hold_or_retire(conn, removed)?;
    }
    if evidence.removed.contains(this_leaf) {
        return outgoing::pause_queued(conn);
    }
    if evidence.added.is_empty() {
        return Ok(());
    }
    peers::record_members(conn, group, &evidence.added)?;
    let epoch = group.epoch().as_u64();
    for subject in &evidence.added {
        outgoing::resume(conn, subject)?;
        if subject != this_leaf && !leaves::admission_blocked(conn, subject)? {
            let hash = Sha256::new()
                .chain_update(this_leaf)
                .chain_update(subject)
                .finalize();
            let jitter = u64::from(u16::from_be_bytes([hash[0], hash[1]])) % JITTER;
            outgoing::schedule(conn, subject, epoch, now.saturating_add(DELAY + jitter))?;
        }
    }
    Ok(())
}

/// Own-group Adds admit one device at a time. The other authenticated
/// leaves in its first Welcome are exactly the eligible older devices.
pub(crate) fn welcome(
    conn: &Connection,
    group: &MlsGroup,
    this_leaf: &[u8; 32],
    now: u64,
) -> Result<(), StoreError> {
    peers::record_members(conn, group, &[*this_leaf])?;
    let previous = group
        .members()
        .filter(|member| member.signature_key.as_slice() != this_leaf)
        .map(|member| <[u8; 32]>::try_from(member.signature_key).map_err(|_| StoreError::Db));
    incoming::admit(conn, now.saturating_add(DELAY), previous)
}
