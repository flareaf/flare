//! An engagement's life on this device after its room exists: who took the
//! seat, which sides are done, whether the cell ended the invite, and when
//! the room closes (docs/guidelines/agents.md A8, A10;
//! docs/guidelines/keys.md K13).

use rusqlite::{Connection, OptionalExtension, Row, params};

use super::super::{StoreError, read_uint, sql_uint};
use super::Role;
use crate::engagement::EngagementSide;

pub(in crate::store) const MIGRATION: &str = r#"
ALTER TABLE engagements ADD COLUMN joiner BLOB CHECK (joiner IS NULL OR length(joiner) = 32);
ALTER TABLE engagements ADD COLUMN notice INTEGER NOT NULL DEFAULT 0 CHECK (notice IN (0, 1));
ALTER TABLE engagements ADD COLUMN ended TEXT CHECK (ended IN ('declined', 'expired'));
"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stage {
    Open,
    Joined,
    Closed,
}

/// The cell ended the invite before anyone took the seat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ended {
    Declined,
    Expired,
}

impl Ended {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        match text {
            "declined" => Some(Self::Declined),
            "expired" => Some(Self::Expired),
            _ => None,
        }
    }

    fn text(self) -> &'static str {
        match self {
            Self::Declined => "declined",
            Self::Expired => "expired",
        }
    }
}

/// One engagement this device takes part in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Room {
    pub mls_id: Vec<u8>,
    pub room_chat_id: Option<String>,
    pub request_id: Option<String>,
    pub selector: String,
    pub role: Role,
    pub stage: Stage,
    pub seat_open: bool,
    pub done_by: Vec<EngagementSide>,
    /// Unix seconds; zero until known.
    pub closes_at: u64,
    pub joiner: Option<[u8; 32]>,
    pub ended: Option<Ended>,
    pub lander: Option<Vec<u8>>,
}

impl Room {
    pub(crate) fn both_done(&self) -> bool {
        [EngagementSide::Client, EngagementSide::Sponsor]
            .iter()
            .all(|side| self.done_by.contains(side))
    }
}

const SELECT: &str = "SELECT mls_id, room_chat_id, request_id, selector, role, state, seat_open,
    done_by, closes_at, joiner, ended, lander FROM engagements";

fn row(row: &Row<'_>) -> rusqlite::Result<Option<Room>> {
    let role = match row.get::<_, String>(4)?.as_str() {
        "sponsor" => Role::Sponsor,
        "client" => Role::Client,
        "agent" => Role::Agent,
        _ => return Ok(None),
    };
    let stage = match row.get::<_, String>(5)?.as_str() {
        "open" => Stage::Open,
        "joined" => Stage::Joined,
        "closed" => Stage::Closed,
        _ => return Ok(None),
    };
    let done_by: String = row.get(7)?;
    let Ok(done_by) = serde_json::from_str(&done_by) else {
        return Ok(None);
    };
    let joiner = row
        .get::<_, Option<Vec<u8>>>(9)?
        .map(<[u8; 32]>::try_from)
        .transpose();
    let Ok(joiner) = joiner else {
        return Ok(None);
    };
    Ok(Some(Room {
        mls_id: row.get(0)?,
        room_chat_id: row.get(1)?,
        request_id: row.get(2)?,
        selector: row.get(3)?,
        role,
        stage,
        seat_open: row.get(6)?,
        done_by,
        closes_at: read_uint(row, 8)?,
        joiner,
        ended: row
            .get::<_, Option<String>>(10)?
            .as_deref()
            .and_then(Ended::parse),
        lander: row.get(11)?,
    }))
}

fn rooms(
    conn: &Connection,
    filter: &str,
    value: &dyn rusqlite::ToSql,
) -> Result<Vec<Room>, StoreError> {
    let mut statement = conn.prepare_cached(&format!("{SELECT} WHERE {filter}"))?;
    let rows = statement.query_map([value], row)?;
    let mut out = Vec::new();
    for row in rows {
        out.extend(row?);
    }
    Ok(out)
}

pub(crate) fn room_row(conn: &Connection, mls_id: &[u8]) -> Result<Option<Room>, StoreError> {
    Ok(conn
        .prepare_cached(&format!("{SELECT} WHERE mls_id = ?1"))?
        .query_row([mls_id], row)
        .optional()?
        .flatten())
}

pub(crate) fn by_selector(conn: &Connection, selector: &str) -> Result<Option<Room>, StoreError> {
    Ok(rooms(conn, "selector = ?1", &selector)?.into_iter().next())
}

/// Every room made for one request (two sponsor devices may each confirm it).
pub(crate) fn by_request(conn: &Connection, request_id: &str) -> Result<Vec<Room>, StoreError> {
    rooms(conn, "request_id = ?1", &request_id)
}

/// Rooms still to close, and sponsor rooms whose seat is still to withdraw.
pub(crate) fn unsettled(conn: &Connection) -> Result<Vec<Room>, StoreError> {
    rooms(
        conn,
        "state != 'closed' OR (role = 'sponsor' AND seat_open = ?1)",
        &true,
    )
}

/// The seat was taken by `joiner`; the room now closes at `closes_at` when
/// given. `notice`: this sponsor device owes its person the join notice.
pub(crate) fn joined(
    conn: &Connection,
    mls_id: &[u8],
    joiner: &[u8; 32],
    closes_at: Option<u64>,
    notice: bool,
) -> Result<(), StoreError> {
    conn.prepare_cached(
        "UPDATE engagements SET state = 'joined', seat_open = 0, joiner = ?2, notice = ?3,
             closes_at = coalesce(?4, closes_at)
         WHERE mls_id = ?1 AND state = 'open'",
    )?
    .execute(params![
        mls_id,
        joiner.as_slice(),
        notice,
        closes_at.map(sql_uint).transpose()?
    ])?;
    Ok(())
}

/// Records one side's Done; false when it was already recorded.
pub(crate) fn mark_done(
    conn: &Connection,
    mls_id: &[u8],
    side: EngagementSide,
) -> Result<bool, StoreError> {
    let Some(mut room) = room_row(conn, mls_id)? else {
        return Ok(false);
    };
    if room.done_by.contains(&side) {
        return Ok(false);
    }
    room.done_by.push(side);
    room.done_by.sort();
    let text = serde_json::to_string(&room.done_by).map_err(|_| StoreError::Db)?;
    conn.prepare_cached("UPDATE engagements SET done_by = ?2 WHERE mls_id = ?1")?
        .execute(params![mls_id, text])?;
    Ok(true)
}

/// The room's closed, as its GroupContext says or as this device decided
/// for a join it refused; nothing is owed for it any more.
pub(crate) fn set_closed(conn: &Connection, mls_id: &[u8]) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "UPDATE engagements SET state = 'closed', notice = 0
             WHERE mls_id = ?1 AND state != 'closed'",
        )?
        .execute([mls_id])?
        == 1)
}

/// The cell's `seat` notice: the invite was declined or expired unjoined.
pub(crate) fn set_ended(conn: &Connection, mls_id: &[u8], ended: Ended) -> Result<(), StoreError> {
    conn.prepare_cached(
        "UPDATE engagements SET seat_open = 0, ended = coalesce(ended, ?2) WHERE mls_id = ?1",
    )?
    .execute(params![mls_id, ended.text()])?;
    Ok(())
}

/// Join notices owed: the room and who joined it.
pub(crate) fn notices(conn: &Connection) -> Result<Vec<Room>, StoreError> {
    rooms(conn, "notice = ?1", &true)
}

pub(crate) fn notice_drawn(conn: &Connection, mls_id: &[u8]) -> Result<(), StoreError> {
    conn.prepare_cached("UPDATE engagements SET notice = 0 WHERE mls_id = ?1")?
        .execute([mls_id])?;
    Ok(())
}

/// A close is queued for the chat, or with `failed`, was queued and failed.
pub(crate) fn close_queued(
    conn: &Connection,
    chat_id: &str,
    failed: bool,
) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM outbox WHERE chat_id = ?1 AND kind = 'commit'
             AND (failed = 0 OR ?2) AND json_extract(intent, '$.kind') = 'close_engagement')",
        )?
        .query_row(params![chat_id, failed], |row| row.get(0))?)
}
