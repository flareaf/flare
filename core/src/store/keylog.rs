//! Verified key-log roots and watch state inside SQLCipher (K5–K7, E2).

mod handles;

pub(crate) use handles::{
    ActKind, HandleState, Observation, ObservationKind, Watch, WatchProgress, handle_state,
    put_vrf_observation, put_watch_progress, record_free, record_take, watch_progress,
};
pub(crate) use handles::{act_page, active_handle, ingest_acts};

use rusqlite::{Connection, OptionalExtension, Row, params};

use super::{StoreError, read_uint, sql_uint};
use crate::codec::unb64url;
use crate::keylog::{Kept, LogHead};

pub(super) const MIGRATION: &str = "CREATE TABLE key_log (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    cell_key BLOB NOT NULL CHECK (length(cell_key) = 32),
    vrf_key BLOB NOT NULL CHECK (length(vrf_key) = 32),
    size INTEGER NOT NULL CHECK (size > 0),
    root BLOB NOT NULL CHECK (length(root) = 32),
    frontier BLOB NOT NULL CHECK (length(frontier) <= 2016 AND length(frontier) % 32 = 0),
    head TEXT NOT NULL CHECK (length(head) <= 4096),
    checked_at INTEGER NOT NULL CHECK (checked_at >= 0)
);
CREATE TABLE handle_watches (
    handle TEXT PRIMARY KEY NOT NULL,
    slot BLOB NOT NULL UNIQUE CHECK (length(slot) = 32),
    baseline INTEGER NOT NULL CHECK (baseline > 0),
    observed_to INTEGER NOT NULL CHECK (observed_to >= baseline),
    consumed INTEGER NOT NULL DEFAULT 0 CHECK (consumed >= 0),
    replay INTEGER NOT NULL DEFAULT 0 CHECK (replay IN (0, 1))
);
CREATE TABLE handle_acts (
    seq INTEGER PRIMARY KEY CHECK (seq > 0),
    handle TEXT NOT NULL REFERENCES handle_watches(handle),
    kind INTEGER NOT NULL CHECK (kind IN (1, 2)),
    at INTEGER NOT NULL CHECK (at >= 0)
);
CREATE INDEX handle_acts_by_handle ON handle_acts (handle);
CREATE TABLE handle_observations (
    leaf_index INTEGER NOT NULL CHECK (leaf_index >= 0),
    kind INTEGER NOT NULL CHECK (kind IN (1, 2, 3)),
    handle TEXT REFERENCES handle_watches(handle),
    CHECK ((kind = 3) = (handle IS NULL)),
    PRIMARY KEY (leaf_index, kind)
) WITHOUT ROWID;
CREATE INDEX handle_observations_by_handle ON handle_observations (handle, leaf_index);
ALTER TABLE account ADD COLUMN handle TEXT REFERENCES handle_watches(handle);
ALTER TABLE contacts ADD COLUMN handle TEXT;
ALTER TABLE contacts ADD COLUMN handle_slot BLOB CHECK (length(handle_slot) = 32);
ALTER TABLE contacts ADD COLUMN handle_index INTEGER CHECK (handle_index >= 0);
ALTER TABLE contacts ADD COLUMN handle_revision INTEGER NOT NULL DEFAULT 0;
ALTER TABLE contacts ADD COLUMN looked_up_at INTEGER CHECK (looked_up_at >= 0);
ALTER TABLE contacts ADD COLUMN auto_verified_at INTEGER CHECK (auto_verified_at >= 0);
ALTER TABLE contacts ADD COLUMN changed_key BLOB CHECK (length(changed_key) = 32);
ALTER TABLE contacts ADD COLUMN changed_index INTEGER CHECK (changed_index >= 0);
ALTER TABLE contacts ADD COLUMN changed_slot BLOB CHECK (length(changed_slot) = 32);
ALTER TABLE contacts ADD COLUMN moved_handle TEXT;
CREATE UNIQUE INDEX contacts_by_handle ON contacts (handle) WHERE handle IS NOT NULL;
CREATE INDEX contacts_lookup_due ON contacts (looked_up_at, id) WHERE handle IS NOT NULL;
CREATE TABLE handle_acts_pending (seq INTEGER PRIMARY KEY CHECK (seq > 0), body TEXT NOT NULL);
ALTER TABLE own_seed ADD COLUMN handles_after INTEGER NOT NULL DEFAULT 0 CHECK (handles_after >= 0);";

const MAX_HEAD: usize = 4096;
const HASH_BYTES: usize = 32;
const MAX_HASHES: usize = i64::BITS as usize - 1;

#[derive(Clone)]
pub(crate) struct Checkpoint {
    pub cell_key: [u8; HASH_BYTES],
    pub vrf_key: [u8; HASH_BYTES],
    pub kept: Kept,
    pub checked_at: u64,
}

fn root(head: &LogHead) -> Option<[u8; HASH_BYTES]> {
    if head.root.len() != 43 {
        return None;
    }
    unb64url(&head.root)?.try_into().ok()
}

fn valid(checkpoint: &Checkpoint) -> Option<[u8; HASH_BYTES]> {
    let Kept {
        size,
        frontier,
        head,
    } = &checkpoint.kept;
    if *size == 0
        || *size != head.size
        || frontier.len() != size.count_ones() as usize
        || frontier.len() > MAX_HASHES
        || head.signature.len() != 86
        || head.as_of.len() > 64
        || head.consistency.len() > u64::BITS as usize
        || head.consistency.iter().any(|hash| hash.len() != 43)
        || head.vrf_key.len() != 43
        || unb64url(&head.vrf_key)?.as_slice() != checkpoint.vrf_key
    {
        return None;
    }
    root(head)
}

fn decode(row: &Row<'_>) -> rusqlite::Result<Checkpoint> {
    let size = read_uint(row, 2)?;
    let root = row.get::<_, [u8; HASH_BYTES]>(3)?;
    let raw = row.get_ref(4)?.as_blob()?;
    let text = row.get_ref(5)?.as_str()?;
    if raw.len() != size.count_ones() as usize * HASH_BYTES
        || raw.len() > MAX_HASHES * HASH_BYTES
        || text.len() > MAX_HEAD
    {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let frontier = raw
        .chunks_exact(HASH_BYTES)
        .map(|hash| hash.try_into().map_err(|_| rusqlite::Error::InvalidQuery))
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let head = serde_json::from_str(text).map_err(|_| rusqlite::Error::InvalidQuery)?;
    let checkpoint = Checkpoint {
        cell_key: row.get(0)?,
        vrf_key: row.get(1)?,
        kept: Kept {
            size,
            frontier,
            head,
        },
        checked_at: read_uint(row, 6)?,
    };
    if valid(&checkpoint) != Some(root) {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(checkpoint)
}

pub(crate) fn get(conn: &Connection) -> Result<Option<Checkpoint>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT cell_key, vrf_key, size, root, frontier, head, checked_at FROM key_log WHERE id = 1",
            [],
            decode,
        )
        .optional()?)
}

/// Only the verified extension of the exact checkpoint read for this check
/// may replace it. In particular, two concurrent checks of different sizes
/// cannot both win if the second one was based on an earlier root.
pub(crate) fn put(
    conn: &Connection,
    prior: Option<&Checkpoint>,
    next: &Checkpoint,
) -> Result<(), StoreError> {
    let next_root = valid(next).ok_or(StoreError::Db)?;
    let size = sql_uint(next.kept.size)?;
    let checked_at = sql_uint(next.checked_at)?;
    let head = serde_json::to_string(&next.kept.head).map_err(|_| StoreError::Db)?;
    let frontier = next.kept.frontier.as_flattened();
    let changed =
        if let Some(prior) = prior {
            let prior_root = root(&prior.kept.head).ok_or(StoreError::Db)?;
            let prior_size = sql_uint(prior.kept.size)?;
            if next.cell_key != prior.cell_key
                || next.vrf_key != prior.vrf_key
                || size < prior_size
                || (size == prior_size && next_root != prior_root)
            {
                return Err(StoreError::Db);
            }
            conn.execute(
                "UPDATE key_log SET size = ?1, root = ?2, frontier = ?3, head = ?4,
                 checked_at = max(checked_at, ?5)
             WHERE id = 1 AND size = ?6 AND root = ?7 AND cell_key = ?8 AND vrf_key = ?9",
                params![
                    size,
                    next_root,
                    frontier,
                    head,
                    checked_at,
                    prior_size,
                    prior_root,
                    next.cell_key,
                    next.vrf_key
                ],
            )?
        } else {
            conn.execute(
            "INSERT INTO key_log (id, cell_key, vrf_key, size, root, frontier, head, checked_at)
             VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7) ON CONFLICT(id) DO NOTHING",
            params![next.cell_key, next.vrf_key, size, next_root, frontier, head, checked_at],
        )?
        };
    (changed == 1).then_some(()).ok_or(StoreError::Db)
}

#[cfg(test)]
mod tests;
