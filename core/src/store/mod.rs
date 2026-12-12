//! The local store: one SQLCipher database per account, opened with a
//! 32-byte key that lives only in the OS keychain (ARCHITECTURE.md C1;
//! docs/guidelines/envelopes.md E2). It holds what the device has
//! received, the MLS state, and what waits to be sent. A change that
//! advances MLS state and records what came of it is one transaction, so a
//! device never acknowledges what it has not stored
//! (docs/guidelines/delivery.md D2).

mod schema;

pub mod account;
pub(crate) mod agent_activity;
pub(crate) mod agent_cards;
pub(crate) mod agent_decisions;
pub(crate) mod agent_renewals;
pub(crate) mod agent_self;
pub(crate) mod agent_status;
pub(crate) mod agent_votes;
pub(crate) mod agents;
pub(crate) mod asks;
pub(crate) mod attachments;
pub(crate) mod calls;
pub(crate) mod card_display;
pub(crate) mod cards;
pub mod chats;
pub mod contacts;
pub(crate) mod copies;
pub(crate) mod deletion;
pub(crate) mod drafts;
pub mod edits;
pub(crate) mod engagements;
pub mod epoch_posting;
pub mod forgotten;
pub(crate) mod history;
pub(crate) mod host_activity;
pub(crate) mod host_engagements;
pub(crate) mod host_files;
pub(crate) mod host_holds;
pub(crate) mod host_settings;
pub(crate) mod keylog;
pub(crate) mod leaves;
pub(crate) mod legacy_refs;
pub(crate) mod link;
pub mod members;
pub mod messages;
pub(crate) mod notices;
pub(crate) mod notify;
pub(crate) mod oauth;
pub mod outbox;
pub mod outbox_trees;
pub(crate) mod own;
pub(crate) mod photos;
pub(crate) mod profiles;
pub(crate) mod push;
pub mod reactions;
pub mod reads;
pub mod receipts;
pub(crate) mod references;
pub(crate) mod requests;
pub(crate) mod search;
pub(crate) mod settings;
pub mod timer;
pub mod uploads;

use std::path::Path;

use rusqlite::{Connection, OpenFlags, Row, Transaction};

use crate::lock::WriterLock;

#[derive(Debug)]
pub enum StoreError {
    /// The database file could not be opened with this key.
    Key,
    /// Any other database failure.
    Db,
}

impl From<rusqlite::Error> for StoreError {
    fn from(_: rusqlite::Error) -> StoreError {
        StoreError::Db
    }
}

pub(crate) fn sql_uint(value: u64) -> Result<i64, StoreError> {
    i64::try_from(value).map_err(|_| StoreError::Db)
}

pub(crate) fn read_uint(row: &Row<'_>, index: usize) -> rusqlite::Result<u64> {
    checked_uint(row.get(index)?, index)
}

pub(crate) fn read_optional_uint(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<u64>> {
    row.get::<_, Option<i64>>(index)?
        .map(|value| checked_uint(value, index))
        .transpose()
}

fn checked_uint(value: i64, index: usize) -> rusqlite::Result<u64> {
    u64::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(index, value))
}

pub struct Store {
    // Field drop order: close SQLCipher/WAL before releasing the profile.
    conn: Connection,
    writer: WriterLock,
}

impl Store {
    #[cfg(test)]
    pub fn open(path: &Path, key: &[u8; 32]) -> Result<Self, StoreError> {
        Self::open_locked(path, key, &WriterLock::for_store_test())
    }

    /// Opens or makes the database only after taking its profile writer lock.
    pub(crate) fn open_locked(
        path: &Path,
        key: &[u8; 32],
        writer: &WriterLock,
    ) -> Result<Self, StoreError> {
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags)?;
        let hex: String = key.iter().map(|byte| format!("{byte:02x}")).collect();
        // A raw key: SQLCipher derives nothing from it.
        conn.execute_batch(&format!("PRAGMA key = \"x'{hex}'\";"))?;
        conn.query_row("SELECT count(*) FROM sqlite_master", [], |row| {
            row.get::<_, i64>(0)
        })
        .map_err(|_| StoreError::Key)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             PRAGMA foreign_keys = ON;
             PRAGMA temp_store = MEMORY;
             PRAGMA secure_delete = ON;",
        )?;
        let mut store = Self {
            conn,
            writer: writer.clone(),
        };
        schema::migrate(&mut store.conn)?;
        // A 1.0.x backup spool never keeps a profile from opening: an entry
        // that cannot be unlinked stays for the next open to try again, and
        // erase removes it strictly. `:memory:` names no profile directory.
        if path != Path::new(":memory:")
            && let Some(profile) = path.parent()
        {
            let _ = crate::account_erase::remove_legacy_backup_spool(profile);
        }
        Ok(store)
    }

    /// Removes the database at `path` and its journal, so a new account
    /// starts from nothing.
    pub(crate) fn remove(path: &Path, _writer: &WriterLock) -> std::io::Result<()> {
        for suffix in ["", "-wal", "-shm"] {
            let mut name = path.as_os_str().to_owned();
            name.push(suffix);
            match std::fs::remove_file(&name) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
        }
        Ok(())
    }

    pub(crate) fn writer(&self) -> WriterLock {
        self.writer.clone()
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Runs `work` in one transaction: all of it is stored, or none.
    pub fn tx<T>(
        &mut self,
        work: impl FnOnce(&Transaction<'_>) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        self.tx_checked(work)
    }

    pub(crate) fn tx_checked<T, E: From<StoreError>>(
        &mut self,
        work: impl FnOnce(&Transaction<'_>) -> Result<T, E>,
    ) -> Result<T, E> {
        let tx = self.conn.transaction().map_err(StoreError::from)?;
        let value = work(&tx)?;
        tx.commit().map_err(StoreError::from)?;
        Ok(value)
    }
}

/// The rows of the MLS state, as `mls::Mls` keeps them.
pub mod mls_rows {
    use rusqlite::{Connection, params};

    use super::StoreError;

    /// One key and value of OpenMLS's storage.
    pub type Row = (Vec<u8>, Vec<u8>);

    pub fn load(conn: &Connection) -> Result<Vec<Row>, StoreError> {
        let mut statement = conn.prepare("SELECT key, value FROM mls")?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn apply(
        conn: &Connection,
        upserts: &[(Vec<u8>, Vec<u8>)],
        deletes: &[Vec<u8>],
    ) -> Result<(), StoreError> {
        let mut put = conn.prepare_cached(
            "INSERT INTO mls (key, value) VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        )?;
        for (key, value) in upserts {
            put.execute(params![key, value])?;
        }
        let mut gone = conn.prepare_cached("DELETE FROM mls WHERE key = ?1")?;
        for key in deletes {
            gone.execute(params![key])?;
        }
        Ok(())
    }
}
