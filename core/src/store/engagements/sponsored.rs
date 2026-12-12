//! The engagements this account sponsors, as this device holds them, for
//! the app's list: newest first, with what rebuilds the link of a seat
//! still open (docs/guidelines/agents.md A8–A10; docs/guidelines/keys.md
//! K13). The secret and the key stay in core; only the link leaves.

use rusqlite::{Connection, Row};

use super::super::{StoreError, read_uint};
use super::Ended;

/// One sponsored engagement's row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Sponsored {
    pub mls_id: Vec<u8>,
    pub room_chat_id: Option<String>,
    pub selector: String,
    pub host: String,
    pub secret: [u8; 32],
    pub key: [u8; 32],
    pub lander: Option<Vec<u8>>,
    pub seat_open: bool,
    pub ended: Option<Ended>,
    pub opened_at: u64,
}

pub(crate) fn sponsored(conn: &Connection) -> Result<Vec<Sponsored>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT mls_id, room_chat_id, selector, host, secret, key, lander, seat_open, ended,
             opened_at
         FROM engagements WHERE role = 'sponsor' ORDER BY opened_at DESC",
    )?;
    let rows = statement.query_map([], row)?;
    let mut out = Vec::new();
    for row in rows {
        out.extend(row?);
    }
    Ok(out)
}

fn row(row: &Row<'_>) -> rusqlite::Result<Option<Sponsored>> {
    let secret: Vec<u8> = row.get(4)?;
    let key: Vec<u8> = row.get(5)?;
    let (Ok(secret), Ok(key)) = (<[u8; 32]>::try_from(secret), <[u8; 32]>::try_from(key)) else {
        return Ok(None);
    };
    Ok(Some(Sponsored {
        mls_id: row.get(0)?,
        room_chat_id: row.get(1)?,
        selector: row.get(2)?,
        host: row.get(3)?,
        secret,
        key,
        lander: row.get(6)?,
        seat_open: row.get(7)?,
        ended: row
            .get::<_, Option<String>>(8)?
            .as_deref()
            .and_then(Ended::parse),
        opened_at: read_uint(row, 9)?,
    }))
}
