//! Contact tokens as the server holds them (docs/guidelines/keys.md K3,
//! K4; ARCHITECTURE.md D4): the selector, the hash of the secret half and
//! never the secret. A selector a contact grant slot reserved can never be
//! registered again.

use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};

use crate::auth::tokens::sha256;
use crate::store::{StoreError, StoreResult};

/// A contact token as the server holds it.
pub struct ContactTokenRow {
    /// The public half: it names the token.
    pub selector: String,
    /// SHA-256 of the secret half (K3).
    pub secret_hash: [u8; 32],
    /// The account whose key packages it unlocks.
    pub identity_key: [u8; 32],
    /// Whether the first claim that hands something out spends it.
    pub once: bool,
    pub expires_at: Option<i64>,
}

const ONCE: &str = "once";
const MANY: &str = "many";

fn token_row(row: &Row<'_>) -> rusqlite::Result<ContactTokenRow> {
    let uses: String = row.get(3)?;
    Ok(ContactTokenRow {
        selector: row.get(0)?,
        secret_hash: row.get(1)?,
        identity_key: row.get(2)?,
        once: uses == ONCE,
        expires_at: row.get(4)?,
    })
}

pub(super) fn get_token(
    conn: &Connection,
    selector: &str,
) -> rusqlite::Result<Option<ContactTokenRow>> {
    let sql = "SELECT selector, secret_hash, identity_key, uses, expires_at \
               FROM contact_tokens WHERE selector = ?1";
    conn.query_row(sql, [selector], token_row).optional()
}

pub(crate) fn insert_contact_token_tx(
    tx: &Transaction<'_>,
    row: &ContactTokenRow,
) -> StoreResult<[u8; 32]> {
    let sql = "INSERT INTO contact_tokens \
               (selector, secret_hash, identity_key, uses, expires_at) \
               SELECT ?1, ?2, ?3, ?4, ?5 \
               WHERE NOT EXISTS (SELECT 1 FROM reach_selector_commitments WHERE commitment = ?6) \
               ON CONFLICT (selector) DO NOTHING";
    let commitment = sha256(row.selector.as_bytes());
    let uses = if row.once { ONCE } else { MANY };
    let inserted = tx.execute(
        sql,
        params![
            row.selector,
            row.secret_hash,
            row.identity_key,
            uses,
            row.expires_at,
            commitment,
        ],
    )?;
    if inserted == 0 {
        return Err(StoreError::Conflict);
    }
    Ok(commitment)
}
