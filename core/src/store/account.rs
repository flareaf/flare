//! The account row, its key packages and its invite (docs/guidelines/keys.md
//! K11, K12; docs/guidelines/app.md F3). The secrets themselves are in the
//! keychain; these are the facts about them.

use rusqlite::{Connection, OptionalExtension, params};

use super::StoreError;
use crate::net::CellAddr;

// Zero is an unstamped name from signup, link, restore or an older store.
pub(crate) struct DisplayName {
    pub name: String,
    pub at: u64,
    pub event: String,
}

pub(crate) fn display_name(conn: &Connection) -> Result<DisplayName, StoreError> {
    Ok(conn.query_row(
        "SELECT name, name_at, name_event FROM account WHERE id = 1",
        [],
        |row| {
            Ok(DisplayName {
                name: row.get(0)?,
                at: super::read_uint(row, 1)?,
                event: row.get(2)?,
            })
        },
    )?)
}

pub(crate) fn set_name(
    conn: &Connection,
    name: &str,
    at: u64,
    event: &str,
) -> Result<bool, StoreError> {
    Ok(conn.execute(
        "UPDATE account SET name = ?1, name_at = ?2, name_event = ?3
         WHERE id = 1 AND (name_at, name_event) < (?2, ?3)",
        params![name, super::sql_uint(at)?, event],
    )? != 0)
}

pub(crate) enum Registration {
    Account,
    Device,
}

pub struct Account {
    pub name: String,
    pub cell_host: String,
    /// The locally configured route to this home, not an advertised URL.
    pub(crate) cell_base: Option<String>,
    /// The server's name (`flareaf.com`), once the cell has said it.
    pub server: Option<String>,
    /// The hosts of the server's cells, as JSON, from `GET /v1/cell`.
    pub cells: Vec<String>,
    /// Set once the cell confirmed the device: registration is done.
    pub device_id: Option<String>,
    pub device_name: Option<String>,
    pub(crate) registration: Registration,
    pub(crate) link_attempt_id: Option<String>,
    pub(crate) access_lost: bool,
}

pub fn insert(conn: &Connection, name: &str, cell_host: &str, now: u64) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO account (id, name, cell_host, created_at) VALUES (1, ?1, ?2, ?3)",
        params![name, cell_host, now as i64],
    )?;
    Ok(())
}

pub fn get(conn: &Connection) -> Result<Option<Account>, StoreError> {
    let row = conn
        .query_row(
            "SELECT name, cell_host, server, cells, device_id, device_name, registration = 'device',
                    link_attempt_id, access_lost_at IS NOT NULL, cell_base FROM account WHERE id = 1",
            [],
            |row| {
                let cells: Option<String> = row.get(3)?;
                Ok(Account {
                    name: row.get(0)?,
                    cell_host: row.get(1)?,
                    server: row.get(2)?,
                    cells: cells
                        .and_then(|text| serde_json::from_str(&text).ok())
                        .unwrap_or_default(),
                    device_id: row.get(4)?,
                    device_name: row.get(5)?,
                    registration: if row.get(6)? { Registration::Device } else { Registration::Account },
                    link_attempt_id: row.get(7)?,
                    access_lost: row.get(8)?,
                    cell_base: row.get(9)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

pub(crate) fn set_cell_base(conn: &Connection, cell: &CellAddr) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE account SET cell_base = ?2
         WHERE id = 1 AND cell_host = ?1 AND cell_base IS NOT ?2",
        params![cell.host, cell.base],
    )?;
    Ok(())
}

pub fn set_server(conn: &Connection, server: &str, cells: &[String]) -> Result<(), StoreError> {
    let cells = serde_json::to_string(cells).unwrap_or_else(|_| "[]".to_owned());
    conn.execute(
        "UPDATE account SET server = ?1, cells = ?2 WHERE id = 1",
        params![server, cells],
    )?;
    Ok(())
}

pub fn set_device(conn: &Connection, device_id: &str) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE account SET device_id = ?1 WHERE id = 1",
        params![device_id],
    )?;
    Ok(())
}

pub(crate) fn set_access_lost(conn: &Connection, at: Option<u64>) -> Result<(), StoreError> {
    let at = at
        .map(i64::try_from)
        .transpose()
        .map_err(|_| StoreError::Db)?;
    conn.execute("UPDATE account SET access_lost_at = ?1 WHERE id = 1", [at])?;
    Ok(())
}

pub fn set_since(conn: &Connection, seq: u64) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE account SET since_seq = ?1 WHERE id = 1",
        params![i64::try_from(seq).unwrap_or(i64::MAX)],
    )?;
    Ok(())
}

/// A stream can only advance its own sequence space. A reset invalidates
/// any other stream still holding items from before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MailboxCursor {
    pub since: Option<u64>,
    pub generation: i64,
}

pub fn mailbox_cursor(conn: &Connection) -> Result<MailboxCursor, StoreError> {
    Ok(conn.query_row(
        "SELECT since_seq, mailbox_generation FROM account WHERE id = 1",
        [],
        |row| {
            let since: Option<i64> = row.get(0)?;
            Ok(MailboxCursor {
                since: since.and_then(|seq| u64::try_from(seq).ok()),
                generation: row.get(1)?,
            })
        },
    )?)
}

pub fn reset_mailbox(conn: &Connection) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE account SET since_seq = NULL, mailbox_generation = mailbox_generation + 1 WHERE id = 1",
        [],
    )?;
    Ok(())
}

pub struct KeyPackageRow {
    pub server_ref: String,
    pub mls_ref: Vec<u8>,
    pub bytes: Vec<u8>,
    pub last_resort: bool,
    pub withdrawn: bool,
    /// When it was made, unix seconds; ignored on insert.
    pub created_at: u64,
}

pub fn key_package_insert(
    conn: &Connection,
    row: &KeyPackageRow,
    now: u64,
) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO key_packages (server_ref, mls_ref, bytes, last_resort, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            row.server_ref,
            row.mls_ref,
            row.bytes,
            row.last_resort,
            now as i64
        ],
    )?;
    Ok(())
}

/// Packages not yet confirmed by the cell, oldest first.
pub fn key_packages_waiting(conn: &Connection) -> Result<Vec<KeyPackageRow>, StoreError> {
    key_packages_where(conn, "uploaded = 0 AND NOT withdrawn")
}

pub fn key_packages_all(conn: &Connection) -> Result<Vec<KeyPackageRow>, StoreError> {
    key_packages_where(conn, "1 = 1")
}

fn key_packages_where(conn: &Connection, filter: &str) -> Result<Vec<KeyPackageRow>, StoreError> {
    let mut statement = conn.prepare(&format!(
        "SELECT server_ref, mls_ref, bytes, last_resort, created_at, withdrawn FROM key_packages
         WHERE {filter} ORDER BY created_at, server_ref"
    ))?;
    let rows = statement.query_map([], |row| {
        Ok(KeyPackageRow {
            server_ref: row.get(0)?,
            mls_ref: row.get(1)?,
            bytes: row.get(2)?,
            last_resort: row.get(3)?,
            created_at: row.get::<_, i64>(4)? as u64,
            withdrawn: row.get(5)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn key_packages_uploaded(conn: &Connection, refs: &[String]) -> Result<(), StoreError> {
    let mut statement =
        conn.prepare_cached("UPDATE key_packages SET uploaded = 1 WHERE server_ref = ?1")?;
    for server_ref in refs {
        statement.execute(params![server_ref])?;
    }
    Ok(())
}

/// After an ambiguous registration the cell may already have handed one
/// of these packages out. Retain its private state for that Welcome, but
/// never offer it again or count it as a usable reserve.
pub(crate) fn key_packages_withdraw(conn: &Connection, refs: &[String]) -> Result<(), StoreError> {
    let mut statement =
        conn.prepare_cached("UPDATE key_packages SET withdrawn = 1 WHERE server_ref = ?1")?;
    for server_ref in refs {
        statement.execute([server_ref])?;
    }
    Ok(())
}

pub fn key_package_delete(conn: &Connection, server_ref: &str) -> Result<(), StoreError> {
    conn.execute(
        "DELETE FROM key_packages WHERE server_ref = ?1",
        params![server_ref],
    )?;
    Ok(())
}

pub struct InviteRow {
    pub selector: String,
    pub host: String,
    pub secret: String,
    pub registered: bool,
}

pub fn invite_get(conn: &Connection) -> Result<Option<InviteRow>, StoreError> {
    let row = conn
        .query_row(
            "SELECT selector, host, secret, registered FROM invite WHERE id = 1",
            [],
            |row| {
                Ok(InviteRow {
                    selector: row.get(0)?,
                    host: row.get(1)?,
                    secret: row.get(2)?,
                    registered: row.get(3)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

pub fn invite_put(conn: &Connection, row: &InviteRow) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO invite (id, selector, host, secret, registered) VALUES (1, ?1, ?2, ?3, ?4)
         ON CONFLICT (id) DO UPDATE SET selector = excluded.selector, host = excluded.host,
           secret = excluded.secret, registered = excluded.registered",
        params![row.selector, row.host, row.secret, row.registered],
    )?;
    Ok(())
}
