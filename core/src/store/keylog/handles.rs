//! Ordered account acts and the first baseline of each proved slot (K6, K7).

mod progress;

pub(crate) use progress::{
    Observation, ObservationKind, WatchProgress, put_vrf_observation, put_watch_progress,
    watch_progress,
};
mod frames;
pub(crate) use frames::{act_page, ingest_acts};

use rusqlite::{Connection, Transaction, params};
use serde::{Deserialize, Serialize};

use super::{StoreError, read_uint, sql_uint};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ActKind {
    Take,
    Free,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct HandleAct {
    pub handle: String,
    pub kind: ActKind,
    pub at: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Watch {
    pub handle: String,
    pub slot: [u8; 32],
    pub from: u64,
}

/// Account state shared only within its encrypted group and sealed offers.
/// Each device verifies the log and keeps its own progress.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct HandleState {
    pub active: Option<String>,
    pub watches: Vec<Watch>,
    pub acts: Vec<HandleAct>,
}

pub(crate) fn handle_state(conn: &Connection) -> Result<HandleState, StoreError> {
    let active = active_handle(conn)?;
    let mut watches =
        conn.prepare_cached("SELECT handle, slot, baseline FROM handle_watches ORDER BY handle")?;
    let watches = watches
        .query_map([], |row| {
            Ok(Watch {
                handle: row.get(0)?,
                slot: row.get(1)?,
                from: read_uint(row, 2)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut acts = conn.prepare_cached("SELECT handle, kind, at FROM handle_acts ORDER BY seq")?;
    let acts = acts
        .query_map([], |row| {
            let kind = match row.get::<_, i64>(1)? {
                1 => ActKind::Take,
                2 => ActKind::Free,
                _ => return Err(rusqlite::Error::InvalidQuery),
            };
            Ok(HandleAct {
                handle: row.get(0)?,
                kind,
                at: read_uint(row, 2)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(HandleState {
        active,
        watches,
        acts,
    })
}

pub(crate) fn active_handle(conn: &Connection) -> Result<Option<String>, StoreError> {
    Ok(
        conn.query_row("SELECT handle FROM account WHERE id = 1", [], |row| {
            row.get(0)
        })?,
    )
}

fn append(tx: &Transaction<'_>, handle: &str, kind: ActKind, at: u64) -> Result<(), StoreError> {
    let kind = match kind {
        ActKind::Take => 1,
        ActKind::Free => 2,
    };
    tx.execute(
        "INSERT INTO handle_acts (handle, kind, at) VALUES (?1, ?2, ?3)",
        params![handle, kind, sql_uint(at)?],
    )?;
    Ok(())
}

fn set_active(tx: &Transaction<'_>, handle: Option<&str>) -> Result<(), StoreError> {
    let updated = tx.execute("UPDATE account SET handle = ?1 WHERE id = 1", [handle])?;
    (updated == 1).then_some(()).ok_or(StoreError::Db)
}

fn insert_watch(tx: &Transaction<'_>, watch: &Watch) -> Result<(), StoreError> {
    if !crate::net::handles::valid_handle(&watch.handle) {
        return Err(StoreError::Db);
    }
    tx.execute(
        "INSERT INTO handle_watches (handle, slot, baseline, observed_to)
         VALUES (?1, ?2, ?3, ?3)",
        params![watch.handle, watch.slot, sql_uint(watch.from)?],
    )?;
    Ok(())
}

fn ensure_prior(tx: &Transaction<'_>, prior: &HandleState) -> Result<(), StoreError> {
    let exact = tx.query_row(
        "SELECT handle IS ?1 AND coalesce((SELECT max(seq) FROM handle_acts), 0) = ?2
         FROM account WHERE id = 1",
        params![
            prior.active,
            i64::try_from(prior.acts.len()).map_err(|_| StoreError::Db)?
        ],
        |row| row.get::<_, bool>(0),
    )?;
    exact.then_some(()).ok_or(StoreError::Db)
}

/// The directory appends a switched handle's free immediately before the
/// new take. One transaction preserves that ordering and the first baseline.
pub(crate) fn record_take(
    tx: &Transaction<'_>,
    prior: &HandleState,
    watch: &Watch,
    at: u64,
) -> Result<bool, StoreError> {
    ensure_prior(tx, prior)?;
    if let Ok(index) = prior
        .watches
        .binary_search_by(|saved| saved.handle.cmp(&watch.handle))
    {
        let saved = &prior.watches[index];
        if saved.slot != watch.slot || saved.from > watch.from {
            return Err(StoreError::Db);
        }
    } else {
        let verified = tx.query_row(
            "SELECT size >= ?1 FROM key_log WHERE id = 1",
            [sql_uint(watch.from)?],
            |row| row.get::<_, bool>(0),
        )?;
        if !verified {
            return Err(StoreError::Db);
        }
        insert_watch(tx, watch)?;
    }
    if prior.active.as_deref() == Some(&watch.handle) {
        return Ok(false);
    }
    if let Some(old) = &prior.active {
        append(tx, old, ActKind::Free, at)?;
    }
    append(tx, &watch.handle, ActKind::Take, at)?;
    set_active(tx, Some(&watch.handle))?;
    Ok(true)
}

pub(crate) fn record_free(
    tx: &Transaction<'_>,
    prior: &HandleState,
    at: u64,
) -> Result<bool, StoreError> {
    ensure_prior(tx, prior)?;
    let Some(handle) = &prior.active else {
        return Ok(false);
    };
    append(tx, handle, ActKind::Free, at)?;
    set_active(tx, None)?;
    Ok(true)
}
