//! Engagements on this device: an agent's requests waiting for the sponsor,
//! the invites this device holds the link of, and the engagement state of
//! the rooms it is in (docs/guidelines/agents.md A8, A9;
//! docs/guidelines/envelopes.md E2, E7, E9; docs/guidelines/keys.md K13).
//! The secret and the bundle key live only here, in the encrypted store.

mod lifecycle;
mod sponsor;
mod sponsored;

pub(super) use lifecycle::MIGRATION as LIFECYCLE_MIGRATION;
pub(crate) use lifecycle::{
    Ended, Room, Stage, by_request, by_selector, close_queued, joined, mark_done, notice_drawn,
    notices, room_row, set_closed, set_ended, unsettled,
};
pub(super) use sponsor::MIGRATION as SPONSOR_MIGRATION;
pub(crate) use sponsor::{sponsor_proved, sponsor_verified};
pub(crate) use sponsored::sponsored;

use rusqlite::{Connection, OptionalExtension, Row, params};

use super::{StoreError, read_uint, sql_uint};
use crate::content::EngagementRequest;
use crate::mls::EngagementState;

pub(super) const MIGRATION: &str = r#"
CREATE TABLE engagement_requests (
    request_id TEXT NOT NULL PRIMARY KEY,
    agent_id TEXT NOT NULL,
    chat_id TEXT NOT NULL,
    body TEXT NOT NULL,
    at INTEGER NOT NULL CHECK (at >= 0),
    state TEXT NOT NULL CHECK (state IN ('pending', 'confirmed', 'ready', 'refused'))
) STRICT;
CREATE TABLE engagements (
    mls_id BLOB NOT NULL PRIMARY KEY,
    room_chat_id TEXT,
    request_id TEXT,
    selector TEXT NOT NULL,
    host TEXT NOT NULL,
    secret BLOB NOT NULL CHECK (length(secret) = 32),
    key BLOB NOT NULL CHECK (length(key) = 32),
    lander BLOB,
    role TEXT NOT NULL CHECK (role IN ('sponsor', 'client', 'agent')),
    state TEXT NOT NULL CHECK (state IN ('open', 'joined', 'closed')),
    seat_open INTEGER NOT NULL CHECK (seat_open IN (0, 1)),
    bundle_epoch INTEGER CHECK (bundle_epoch >= 0),
    announce INTEGER NOT NULL CHECK (announce IN (0, 1)),
    done_by TEXT NOT NULL DEFAULT '[]',
    opened_at INTEGER NOT NULL CHECK (opened_at >= 0),
    closes_at INTEGER NOT NULL CHECK (closes_at >= 0)
) STRICT;
CREATE TABLE engagement_rooms (
    mls_id BLOB NOT NULL PRIMARY KEY,
    state TEXT NOT NULL
) STRICT;
"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RequestState {
    Pending,
    Confirmed,
    Ready,
    Refused,
}

impl RequestState {
    fn text(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Confirmed => "confirmed",
            Self::Ready => "ready",
            Self::Refused => "refused",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "pending" => Self::Pending,
            "confirmed" => Self::Confirmed,
            "ready" => Self::Ready,
            "refused" => Self::Refused,
            _ => return None,
        })
    }
}

/// An agent's request, as received in its sponsor room.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Request {
    pub agent_id: String,
    /// The sponsor room it arrived in.
    pub chat_id: String,
    pub body: EngagementRequest,
    pub at: u64,
    pub state: RequestState,
}

pub(crate) fn insert_request(conn: &Connection, request: &Request) -> Result<bool, StoreError> {
    let body = serde_json::to_string(&request.body).map_err(|_| StoreError::Db)?;
    Ok(conn
        .prepare_cached(
            "INSERT INTO engagement_requests (request_id, agent_id, chat_id, body, at, state)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT (request_id) DO NOTHING",
        )?
        .execute(params![
            request.body.request_id,
            request.agent_id,
            request.chat_id,
            body,
            sql_uint(request.at)?,
            request.state.text(),
        ])?
        == 1)
}

pub(crate) fn request(conn: &Connection, id: &str) -> Result<Option<Request>, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT agent_id, chat_id, body, at, state FROM engagement_requests
             WHERE request_id = ?1",
        )?
        .query_row([id], request_row)
        .optional()?
        .flatten())
}

/// Pending requests that arrived after the `after` row, newest first.
pub(crate) fn pending(
    conn: &Connection,
    after: i64,
    limit: usize,
) -> Result<Vec<Request>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT agent_id, chat_id, body, at, state FROM engagement_requests
         WHERE state = 'pending' AND rowid > ?1 ORDER BY at DESC, request_id LIMIT ?2",
    )?;
    let limit = i64::try_from(limit).map_err(|_| StoreError::Db)?;
    let rows = statement.query_map(params![after, limit], request_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.extend(row?);
    }
    Ok(out)
}

/// The newest request's row, for the notifications' arrival bound.
pub(crate) fn arrival_bound(conn: &Connection) -> Result<i64, StoreError> {
    Ok(conn
        .prepare_cached("SELECT coalesce(max(rowid), 0) FROM engagement_requests")?
        .query_row([], |row| row.get(0))?)
}

/// Moves a request on from `from`; false when it was not in that state.
pub(crate) fn settle_request(
    conn: &Connection,
    id: &str,
    from: &[RequestState],
    to: RequestState,
    body: Option<&EngagementRequest>,
) -> Result<bool, StoreError> {
    let current = request(conn, id)?;
    if !current.is_some_and(|row| from.contains(&row.state)) {
        return Ok(false);
    }
    let body = body
        .map(serde_json::to_string)
        .transpose()
        .map_err(|_| StoreError::Db)?;
    Ok(conn
        .prepare_cached(
            "UPDATE engagement_requests SET state = ?2, body = coalesce(?3, body)
             WHERE request_id = ?1",
        )?
        .execute(params![id, to.text(), body])?
        == 1)
}

fn request_row(row: &Row<'_>) -> rusqlite::Result<Option<Request>> {
    let body: String = row.get(2)?;
    let state: String = row.get(4)?;
    let (Ok(body), Some(state)) = (serde_json::from_str(&body), RequestState::parse(&state)) else {
        return Ok(None);
    };
    Ok(Some(Request {
        agent_id: row.get(0)?,
        chat_id: row.get(1)?,
        body,
        at: read_uint(row, 3)?,
        state,
    }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    Sponsor,
    Client,
    Agent,
}

impl Role {
    fn text(self) -> &'static str {
        match self {
            Self::Sponsor => "sponsor",
            Self::Client => "client",
            Self::Agent => "agent",
        }
    }
}

/// An invite this device holds the link of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Held {
    pub mls_id: Vec<u8>,
    pub room_chat_id: Option<String>,
    pub request_id: Option<String>,
    pub selector: String,
    pub host: String,
    pub secret: [u8; 32],
    pub key: [u8; 32],
    /// The lander's wire; learned from the bundle when another device made it.
    pub lander: Option<Vec<u8>>,
    pub seat_open: bool,
    pub bundle_epoch: Option<u64>,
    /// This device made the room and still owes the agent its setting and link.
    pub announce: bool,
    pub opened_at: u64,
    pub closes_at: u64,
}

pub(crate) fn insert(conn: &Connection, held: &Held, role: Role) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "INSERT INTO engagements (mls_id, room_chat_id, request_id, selector, host, secret,
                 key, lander, role, state, seat_open, bundle_epoch, announce, opened_at, closes_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'open', ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT (mls_id) DO NOTHING",
        )?
        .execute(params![
            held.mls_id,
            held.room_chat_id,
            held.request_id,
            held.selector,
            held.host,
            held.secret.as_slice(),
            held.key.as_slice(),
            held.lander,
            role.text(),
            held.seat_open,
            held.bundle_epoch.map(sql_uint).transpose()?,
            held.announce,
            sql_uint(held.opened_at)?,
            sql_uint(held.closes_at)?,
        ])?
        == 1)
}

const SELECT_HELD: &str = "SELECT mls_id, room_chat_id, request_id, selector, host, secret, key,
    lander, seat_open, bundle_epoch, announce, opened_at, closes_at FROM engagements";

/// Invites whose seat is still open, for refreshing their bundles.
pub(crate) fn open_seats(conn: &Connection) -> Result<Vec<Held>, StoreError> {
    let mut statement = conn.prepare_cached(&format!(
        "{SELECT_HELD} WHERE seat_open = 1 AND state = 'open' ORDER BY opened_at"
    ))?;
    let rows = statement.query_map([], held_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.extend(row?);
    }
    Ok(out)
}

fn held_row(row: &Row<'_>) -> rusqlite::Result<Option<Held>> {
    let secret: Vec<u8> = row.get(5)?;
    let key: Vec<u8> = row.get(6)?;
    let (Ok(secret), Ok(key)) = (<[u8; 32]>::try_from(secret), <[u8; 32]>::try_from(key)) else {
        return Ok(None);
    };
    Ok(Some(Held {
        mls_id: row.get(0)?,
        room_chat_id: row.get(1)?,
        request_id: row.get(2)?,
        selector: row.get(3)?,
        host: row.get(4)?,
        secret,
        key,
        lander: row.get(7)?,
        seat_open: row.get(8)?,
        bundle_epoch: row
            .get::<_, Option<i64>>(9)?
            .and_then(|epoch| u64::try_from(epoch).ok()),
        announce: row.get(10)?,
        opened_at: read_uint(row, 11)?,
        closes_at: read_uint(row, 12)?,
    }))
}

/// The cell stored a bundle of `epoch` or later; never moves backwards.
pub(crate) fn set_bundle_epoch(
    conn: &Connection,
    mls_id: &[u8],
    epoch: u64,
) -> Result<(), StoreError> {
    conn.prepare_cached(
        "UPDATE engagements SET bundle_epoch = ?2
         WHERE mls_id = ?1 AND (bundle_epoch IS NULL OR bundle_epoch < ?2)",
    )?
    .execute(params![mls_id, sql_uint(epoch)?])?;
    Ok(())
}

pub(crate) fn set_lander(
    conn: &Connection,
    mls_id: &[u8],
    lander: &[u8],
) -> Result<(), StoreError> {
    conn.prepare_cached("UPDATE engagements SET lander = ?2 WHERE mls_id = ?1 AND lander IS NULL")?
        .execute(params![mls_id, lander])?;
    Ok(())
}

/// The cell no longer holds the invite: taken, declined, withdrawn or ended.
pub(crate) fn seat_gone(conn: &Connection, mls_id: &[u8]) -> Result<(), StoreError> {
    conn.prepare_cached("UPDATE engagements SET seat_open = 0 WHERE mls_id = ?1")?
        .execute([mls_id])?;
    Ok(())
}

pub(crate) fn announced(conn: &Connection, mls_id: &[u8]) -> Result<(), StoreError> {
    conn.prepare_cached("UPDATE engagements SET announce = 0 WHERE mls_id = ?1")?
        .execute([mls_id])?;
    Ok(())
}

/// What the room's authenticated GroupContext says, kept for checks made
/// without loading the group (the host's room list, settings routing).
pub(crate) fn remember_room(
    conn: &Connection,
    mls_id: &[u8],
    state: &EngagementState,
) -> Result<(), StoreError> {
    let text = serde_json::to_string(state).map_err(|_| StoreError::Db)?;
    conn.prepare_cached(
        "INSERT INTO engagement_rooms (mls_id, state) VALUES (?1, ?2)
         ON CONFLICT (mls_id) DO UPDATE SET state = excluded.state",
    )?
    .execute(params![mls_id, text])?;
    Ok(())
}

pub(crate) fn room(
    conn: &Connection,
    mls_id: &[u8],
) -> Result<Option<EngagementState>, StoreError> {
    let text: Option<String> = conn
        .prepare_cached("SELECT state FROM engagement_rooms WHERE mls_id = ?1")?
        .query_row([mls_id], |row| row.get(0))
        .optional()?;
    Ok(text.and_then(|text| serde_json::from_str(&text).ok()))
}

pub(crate) fn rooms(conn: &Connection) -> Result<Vec<(Vec<u8>, EngagementState)>, StoreError> {
    let mut statement = conn.prepare_cached("SELECT mls_id, state FROM engagement_rooms")?;
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get::<_, String>(1)?)))?;
    let mut out = Vec::new();
    for row in rows {
        let (mls_id, text) = row?;
        if let Ok(state) = serde_json::from_str(&text) {
            out.push((mls_id, state));
        }
    }
    Ok(out)
}
