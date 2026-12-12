//! The sponsor's agent roster and exact pending chat creation requests
//! (docs/guidelines/envelopes.md E2; docs/guidelines/agents.md A3–A5).

use rusqlite::{Connection, OptionalExtension, Row, params, types::ValueRef};

use super::{StoreError, sql_uint};

pub(super) const MIGRATION: &str = "CREATE TABLE agents (
    id TEXT NOT NULL PRIMARY KEY,
    agent_key BLOB NOT NULL UNIQUE CHECK (length(agent_key) = 32),
    label TEXT NOT NULL,
    card BLOB,
    envelope BLOB,
    credential_expires_at INTEGER NOT NULL CHECK (credential_expires_at >= 0),
    chat_id TEXT REFERENCES chats(id) ON DELETE SET NULL,
    state TEXT NOT NULL CHECK (state IN ('joining', 'active', 'revoked')),
    needs_renewal INTEGER NOT NULL,
    expires_at INTEGER NOT NULL CHECK (expires_at >= 0),
    last_seen_at INTEGER CHECK (last_seen_at >= 0),
    approved_on TEXT NOT NULL,
    tried_at INTEGER CHECK (tried_at >= 0),
    created_at INTEGER NOT NULL CHECK (created_at >= 0)
);
CREATE TABLE agent_chat_origin (
    agent_id TEXT NOT NULL PRIMARY KEY REFERENCES agents(id),
    chat_id TEXT NOT NULL,
    creation_key TEXT NOT NULL UNIQUE,
    member_ref TEXT NOT NULL,
    token_hash TEXT NOT NULL,
    packages_json TEXT NOT NULL
);
CREATE TABLE agent_admission_material (
    agent_id TEXT NOT NULL PRIMARY KEY REFERENCES agents(id) ON DELETE CASCADE,
    envelope BLOB NOT NULL,
    card BLOB NOT NULL
);";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum State {
    Joining,
    Active,
    Revoked,
}

impl State {
    fn text(self) -> &'static str {
        match self {
            Self::Joining => "joining",
            Self::Active => "active",
            Self::Revoked => "revoked",
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
#[cfg_attr(test, derive(Debug))]
pub(crate) struct StoredAgent {
    pub id: String,
    pub key: [u8; 32],
    pub label: String,
    pub card: Option<Vec<u8>>,
    pub envelope: Option<Vec<u8>>,
    pub chat_id: Option<String>,
    pub state: State,
    pub needs_renewal: bool,
    pub expires_at: u64,
    pub last_seen_at: Option<u64>,
    pub approved_on: String,
    pub tried_at: Option<u64>,
    pub created_at: u64,
}

macro_rules! select_agents {
    ($suffix:literal) => {
        concat!(
            "SELECT id, agent_key, label, card, envelope, chat_id, state, needs_renewal,
                expires_at, last_seen_at, approved_on, tried_at, created_at FROM agents ",
            $suffix
        )
    };
}

fn agent(row: &Row<'_>) -> rusqlite::Result<StoredAgent> {
    Ok(StoredAgent {
        id: row.get(0)?,
        key: row.get(1)?,
        label: row.get(2)?,
        card: row.get(3)?,
        envelope: row.get(4)?,
        chat_id: row.get(5)?,
        state: match row.get_ref(6)? {
            ValueRef::Text(b"joining") => State::Joining,
            ValueRef::Text(b"active") => State::Active,
            _ => State::Revoked, // The schema restricts the states; fail closed.
        },
        needs_renewal: row.get(7)?,
        expires_at: row.get::<_, i64>(8)? as u64,
        last_seen_at: row.get::<_, Option<i64>>(9)?.map(|value| value as u64),
        approved_on: row.get(10)?,
        tried_at: row.get::<_, Option<i64>>(11)?.map(|value| value as u64),
        created_at: row.get::<_, i64>(12)? as u64,
    })
}

/// Replayed approvals cannot relabel an agent, replace its key, or move its chat.
/// The expiry of the exact local bytes is separate from the newest server expiry.
/// False means the matching row was already revoked. An identity conflict errors.
pub(crate) fn upsert(conn: &Connection, entry: &StoredAgent) -> Result<bool, StoreError> {
    let changed = conn.execute(
        "INSERT INTO agents (id, agent_key, label, card, envelope, chat_id, state, needs_renewal,
            expires_at, last_seen_at, approved_on, tried_at, created_at, credential_expires_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8 AND ?7 <> 'revoked', ?9, ?10, ?11, ?12, ?13,
                 CASE WHEN ?4 IS NOT NULL OR ?5 IS NOT NULL THEN ?9 ELSE 0 END)
         ON CONFLICT (id) DO UPDATE SET
            chat_id = coalesce(agents.chat_id, excluded.chat_id),
            state = CASE WHEN excluded.state = 'revoked' THEN 'revoked' ELSE agents.state END,
            card = CASE WHEN excluded.credential_expires_at > agents.credential_expires_at
                        THEN excluded.card ELSE agents.card END,
            envelope = CASE WHEN excluded.credential_expires_at > agents.credential_expires_at
                            THEN excluded.envelope ELSE agents.envelope END,
            credential_expires_at = max(agents.credential_expires_at, excluded.credential_expires_at),
            needs_renewal = CASE WHEN excluded.state = 'revoked' THEN 0
                WHEN excluded.credential_expires_at > agents.credential_expires_at
                     AND excluded.credential_expires_at >= agents.expires_at THEN excluded.needs_renewal
                ELSE agents.needs_renewal OR excluded.expires_at > agents.expires_at END,
            expires_at = max(agents.expires_at, excluded.expires_at),
            last_seen_at = coalesce(max(agents.last_seen_at, excluded.last_seen_at),
                                   agents.last_seen_at, excluded.last_seen_at)
         WHERE agents.agent_key = excluded.agent_key AND agents.state <> 'revoked'",
        params![
            entry.id, entry.key, entry.label, entry.card, entry.envelope, entry.chat_id,
            entry.state.text(), entry.needs_renewal, sql_uint(entry.expires_at)?,
            entry.last_seen_at.map(sql_uint).transpose()?, entry.approved_on,
            entry.tried_at.map(sql_uint).transpose()?, sql_uint(entry.created_at)?,
        ],
    )? != 0;
    if changed {
        return Ok(true);
    }
    let matches = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM agents WHERE id = ?1 AND agent_key = ?2)",
        params![entry.id, entry.key],
        |row| row.get::<_, bool>(0),
    )?;
    if !matches {
        return Err(StoreError::Db);
    }
    seen(conn, &entry.id, entry.expires_at, entry.last_seen_at, false)
}

pub(crate) fn by_id(conn: &Connection, id: &str) -> Result<Option<StoredAgent>, StoreError> {
    let mut statement = conn.prepare_cached(select_agents!("WHERE id = ?1"))?;
    Ok(statement.query_row([id], agent).optional()?)
}

pub(crate) fn by_key(conn: &Connection, key: &[u8; 32]) -> Result<Option<StoredAgent>, StoreError> {
    let mut statement = conn.prepare_cached(select_agents!("WHERE agent_key = ?1"))?;
    Ok(statement.query_row([key], agent).optional()?)
}

pub(crate) fn list(conn: &Connection) -> Result<Vec<StoredAgent>, StoreError> {
    let mut statement = conn.prepare_cached(select_agents!("ORDER BY created_at DESC, id"))?;
    Ok(statement.query_map([], agent)?.collect::<Result<_, _>>()?)
}

/// Retain the newest server observations. True means this call first revoked the row.
pub(crate) fn seen(
    conn: &Connection,
    id: &str,
    expires_at: u64,
    last_seen_at: Option<u64>,
    revoked: bool,
) -> Result<bool, StoreError> {
    let expires_at = sql_uint(expires_at)?;
    let last_seen_at = last_seen_at.map(sql_uint).transpose()?;
    let mut statement = conn.prepare_cached(
        "UPDATE agents SET expires_at = max(expires_at, ?2),
            last_seen_at = coalesce(max(last_seen_at, ?3), last_seen_at, ?3),
            needs_renewal = CASE WHEN ?4 OR state = 'revoked' THEN 0
                                 ELSE needs_renewal OR ?2 > expires_at END,
            state = CASE WHEN ?4 THEN 'revoked' ELSE state END
         WHERE id = ?1 AND (NOT ?4 OR state <> 'revoked')",
    )?;
    let changed = statement.execute(params![id, expires_at, last_seen_at, revoked])? != 0;
    if revoked && !changed {
        statement.execute(params![id, expires_at, last_seen_at, false])?;
    }
    Ok(revoked && changed)
}

/// A hidden chat can be bound while joining; only that same chat can finish.
pub(crate) fn set_chat(
    conn: &Connection,
    id: &str,
    chat_id: &str,
    state: State,
) -> Result<bool, StoreError> {
    Ok(conn.execute(
        "UPDATE agents SET chat_id = ?2, state = ?3
         WHERE id = ?1 AND (chat_id IS NULL OR chat_id = ?2)
             AND ?3 <> 'revoked' AND (state = 'joining' OR state = ?3)",
        params![id, chat_id, state.text()],
    )? != 0)
}

pub(crate) fn revoke(conn: &Connection, id: &str) -> Result<bool, StoreError> {
    Ok(conn.execute(
        "UPDATE agents SET state = 'revoked', needs_renewal = 0 WHERE id = ?1 AND state <> 'revoked'",
        [id],
    )? != 0)
}

/// Install verified renewal bytes even if a roster read observed the new expiry first.
pub(crate) fn set_card(
    conn: &Connection,
    id: &str,
    card: &[u8],
    envelope: &[u8],
    expires_at: u64,
) -> Result<bool, StoreError> {
    let expires_at = sql_uint(expires_at)?;
    conn.execute(
        "INSERT INTO agent_admission_material (agent_id, envelope, card)
         SELECT id, envelope, card FROM agents
         WHERE id = ?1 AND state = 'joining' AND credential_expires_at < ?2
           AND envelope IS NOT NULL AND card IS NOT NULL
         ON CONFLICT (agent_id) DO NOTHING",
        params![id, expires_at],
    )?;
    Ok(conn.execute(
        "UPDATE agents SET card = ?2, envelope = ?3, credential_expires_at = ?4,
            needs_renewal = expires_at > ?4, expires_at = max(expires_at, ?4)
         WHERE id = ?1 AND state <> 'revoked' AND (?4 > credential_expires_at OR
             (?4 = credential_expires_at AND (card IS NULL OR envelope IS NULL)
                 AND (card IS NULL OR card = ?2) AND (envelope IS NULL OR envelope = ?3)))",
        params![id, card, envelope, expires_at],
    )? != 0)
}

pub(crate) struct AdmissionMaterial {
    pub envelope: Vec<u8>,
    pub card: Vec<u8>,
}

pub(crate) fn admission_material(
    conn: &Connection,
    id: &str,
) -> Result<Option<AdmissionMaterial>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT envelope, card FROM agent_admission_material WHERE agent_id = ?1",
            [id],
            |row| {
                Ok(AdmissionMaterial {
                    envelope: row.get(0)?,
                    card: row.get(1)?,
                })
            },
        )
        .optional()?)
}

pub(crate) fn clear_admission_material(conn: &Connection, id: &str) -> Result<(), StoreError> {
    conn.execute(
        "DELETE FROM agent_admission_material WHERE agent_id = ?1",
        [id],
    )?;
    Ok(())
}

pub(crate) fn set_needs_renewal(
    conn: &Connection,
    id: &str,
    value: bool,
) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE agents SET needs_renewal = ?2 OR expires_at > credential_expires_at
         WHERE id = ?1 AND state <> 'revoked'",
        params![id, value],
    )?;
    Ok(())
}

pub(crate) fn joining_due(
    conn: &Connection,
    due_before: u64,
) -> Result<Vec<StoredAgent>, StoreError> {
    let mut statement = conn.prepare_cached(select_agents!(
        "WHERE state = 'joining' AND (tried_at IS NULL OR tried_at <= ?1)
         ORDER BY tried_at, created_at, id"
    ))?;
    Ok(statement
        .query_map([sql_uint(due_before)?], agent)?
        .collect::<Result<_, _>>()?)
}

pub(crate) fn touch_attempt(conn: &Connection, id: &str, now: u64) -> Result<bool, StoreError> {
    Ok(conn.execute(
        "UPDATE agents SET tried_at = ?2
         WHERE id = ?1 AND state = 'joining' AND (tried_at IS NULL OR tried_at < ?2)",
        params![id, sql_uint(now)?],
    )? != 0)
}

pub(crate) fn revoked_in(conn: &Connection, chat_id: &str) -> Result<Vec<[u8; 32]>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT m.identity FROM members m JOIN agents a ON a.agent_key = m.identity
         WHERE m.chat_id = ?1 AND m.kind = 'agent' AND m.left_at IS NULL AND a.state = 'revoked'
         ORDER BY m.identity",
    )?;
    Ok(statement
        .query_map([chat_id], |row| row.get(0))?
        .collect::<Result<_, _>>()?)
}

pub(crate) fn chats_holding(conn: &Connection, key: &[u8; 32]) -> Result<Vec<String>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT chat_id FROM members WHERE identity = ?1 AND kind = 'agent' AND left_at IS NULL
         ORDER BY chat_id",
    )?;
    Ok(statement
        .query_map([key], |row| row.get(0))?
        .collect::<Result<_, _>>()?)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ChatOrigin {
    pub chat_id: String,
    pub creation_key: String,
    pub member_ref: String,
    pub token_hash: String,
    pub packages_json: String,
}

pub(crate) fn origin(conn: &Connection, id: &str) -> Result<Option<ChatOrigin>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT chat_id, creation_key, member_ref, token_hash, packages_json
         FROM agent_chat_origin WHERE agent_id = ?1",
    )?;
    Ok(statement
        .query_row([id], |row| {
            Ok(ChatOrigin {
                chat_id: row.get(0)?,
                creation_key: row.get(1)?,
                member_ref: row.get(2)?,
                token_hash: row.get(3)?,
                packages_json: row.get(4)?,
            })
        })
        .optional()?)
}

/// Save before registering epoch zero. Only the identical request can be saved again.
pub(crate) fn save_origin(
    conn: &Connection,
    id: &str,
    request: &ChatOrigin,
) -> Result<(), StoreError> {
    let changed = conn.execute(
        "INSERT INTO agent_chat_origin (agent_id, chat_id, creation_key, member_ref, token_hash, packages_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (agent_id) DO UPDATE SET creation_key = excluded.creation_key
         WHERE agent_chat_origin.chat_id = excluded.chat_id
           AND agent_chat_origin.creation_key = excluded.creation_key
           AND agent_chat_origin.member_ref = excluded.member_ref
           AND agent_chat_origin.token_hash = excluded.token_hash
           AND agent_chat_origin.packages_json = excluded.packages_json",
        params![id, request.chat_id, request.creation_key, request.member_ref, request.token_hash, request.packages_json],
    )?;
    if changed == 1 {
        Ok(())
    } else {
        Err(StoreError::Db)
    }
}

pub(crate) fn clear_origin(conn: &Connection, id: &str) -> Result<(), StoreError> {
    conn.execute("DELETE FROM agent_chat_origin WHERE agent_id = ?1", [id])?;
    Ok(())
}

#[cfg(test)]
#[path = "agents_tests.rs"]
mod tests;
