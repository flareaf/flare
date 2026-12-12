//! Per-slot cursor and sparse, ordered outcomes of verified pages (K6, E2).

use rusqlite::{Connection, Transaction, params};

use super::{StoreError, Watch, read_uint, sql_uint};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct WatchProgress {
    pub size: u64,
    pub consumed: u64,
    pub replay: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ObservationKind {
    Foreign,
    ServerFreed,
    ForeignVrfKey,
}

impl ObservationKind {
    fn sql(self) -> i64 {
        match self {
            Self::Foreign => 1,
            Self::ServerFreed => 2,
            Self::ForeignVrfKey => 3,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Observation {
    pub index: u64,
    pub kind: ObservationKind,
}

pub(crate) fn watch_progress(
    conn: &Connection,
    watch: &Watch,
) -> Result<WatchProgress, StoreError> {
    Ok(conn.query_row(
        "SELECT observed_to, consumed, replay FROM handle_watches
         WHERE handle = ?1 AND slot = ?2 AND baseline = ?3",
        params![watch.handle, watch.slot, sql_uint(watch.from)?],
        |row| {
            Ok(WatchProgress {
                size: read_uint(row, 0)?,
                consumed: read_uint(row, 1)?,
                replay: row.get(2)?,
            })
        },
    )?)
}

fn prior_observations(tx: &Transaction<'_>, handle: &str) -> Result<Vec<Observation>, StoreError> {
    let mut query = tx.prepare_cached(
        "SELECT leaf_index, kind FROM handle_observations WHERE handle = ?1 ORDER BY leaf_index",
    )?;
    Ok(query
        .query_map([handle], |row| {
            let kind = match row.get::<_, i64>(1)? {
                1 => ObservationKind::Foreign,
                2 => ObservationKind::ServerFreed,
                _ => return Err(rusqlite::Error::InvalidQuery),
            };
            Ok(Observation {
                index: read_uint(row, 0)?,
                kind,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

/// Store only the result of a verified range, in the checkpoint transaction.
/// A replay changes just this slot's classifications and does not re-emit
/// notices for a classification it already made.
pub(crate) fn put_watch_progress(
    tx: &Transaction<'_>,
    watch: &Watch,
    prior: &WatchProgress,
    next: &WatchProgress,
    observations: &[Observation],
) -> Result<Vec<Observation>, StoreError> {
    let start = if prior.replay { watch.from } else { prior.size };
    if next.replay
        || next.size < prior.size
        || next.consumed < prior.consumed
        || observations.iter().any(|obs| {
            obs.index < start
                || obs.index >= next.size
                || obs.kind == ObservationKind::ForeignVrfKey
        })
        || observations
            .windows(2)
            .any(|pair| pair[0].index >= pair[1].index)
    {
        return Err(StoreError::Db);
    }
    let changed = tx.execute(
        "UPDATE handle_watches SET observed_to = ?4, consumed = ?5, replay = 0
         WHERE handle = ?1 AND slot = ?2 AND baseline = ?3
           AND observed_to = ?6 AND consumed = ?7 AND replay = ?8
           AND ?4 <= (SELECT size FROM key_log WHERE id = 1)
           AND ?5 <= (SELECT count(*) FROM handle_acts WHERE handle = ?1)",
        params![
            watch.handle,
            watch.slot,
            sql_uint(watch.from)?,
            sql_uint(next.size)?,
            sql_uint(next.consumed)?,
            sql_uint(prior.size)?,
            sql_uint(prior.consumed)?,
            prior.replay
        ],
    )?;
    if changed != 1 {
        return Err(StoreError::Db);
    }

    let old = if prior.replay {
        let old = prior_observations(tx, &watch.handle)?;
        tx.execute(
            "DELETE FROM handle_observations WHERE handle = ?1",
            [&watch.handle],
        )?;
        old
    } else {
        Vec::new()
    };
    let mut insert = tx.prepare_cached(
        "INSERT INTO handle_observations (leaf_index, kind, handle) VALUES (?1, ?2, ?3)",
    )?;
    let mut fresh = Vec::new();
    for obs in observations {
        insert.execute(params![sql_uint(obs.index)?, obs.kind.sql(), watch.handle])?;
        let unchanged = old
            .binary_search_by_key(&obs.index, |old| old.index)
            .is_ok_and(|position| old[position] == *obs);
        if !unchanged {
            fresh.push(*obs);
        }
    }
    Ok(fresh)
}

/// A later VRF-key leaf is global evidence, not tied to a watched slot.
pub(crate) fn put_vrf_observation(tx: &Transaction<'_>, index: u64) -> Result<bool, StoreError> {
    let index = sql_uint(index)?;
    let covered = tx.query_row(
        "SELECT ?1 > 0 AND ?1 < size FROM key_log WHERE id = 1",
        [index],
        |row| row.get::<_, bool>(0),
    )?;
    if !covered {
        return Err(StoreError::Db);
    }
    Ok(tx.execute(
        "INSERT INTO handle_observations (leaf_index, kind) VALUES (?1, ?2)
         ON CONFLICT (leaf_index, kind) DO NOTHING",
        params![index, ObservationKind::ForeignVrfKey.sql()],
    )? != 0)
}
