//! Authenticated agent proposals and account-level consent in SQLCipher
//! (ARCHITECTURE.md §6; docs/guidelines/envelopes.md E1, E2, E4; Q10, Q31).

use std::collections::HashMap;

use rusqlite::{
    Connection, OptionalExtension, Row, ToSql, params, params_from_iter, types::ValueRef,
};

use super::{StoreError, sql_uint};
use crate::agents::AgentPackage;

pub(super) const MIGRATION: &str = "CREATE TABLE agent_proposals (
    chat_id TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    agent_key BLOB NOT NULL CHECK (length(agent_key) = 32),
    sponsor BLOB NOT NULL CHECK (length(sponsor) = 32),
    proposer BLOB NOT NULL CHECK (length(proposer) = 32),
    package_digest BLOB NOT NULL CHECK (length(package_digest) = 32),
    expires_at INTEGER NOT NULL CHECK (expires_at > 0),
    epoch INTEGER NOT NULL CHECK (epoch >= 0),
    state TEXT NOT NULL CHECK (state IN ('open', 'adding', 'added', 'refused')),
    card BLOB,
    key_package TEXT,
    server_ref TEXT,
    CHECK ((key_package IS NULL) = (server_ref IS NULL)),
    PRIMARY KEY (chat_id, agent_key)
);
CREATE TABLE agent_consents (
    chat_id TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    agent_key BLOB NOT NULL CHECK (length(agent_key) = 32),
    voter BLOB NOT NULL CHECK (length(voter) = 32),
    allow INTEGER NOT NULL CHECK (allow IN (0, 1)),
    sent_at INTEGER NOT NULL CHECK (sent_at > 0),
    event_id TEXT NOT NULL,
    PRIMARY KEY (chat_id, agent_key, voter)
);";

/// An E4-checked public package and its exact authenticated proposing device.
/// `package_digest` hashes the public TLS bytes, never the card or delivery ref.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Binding {
    pub agent_key: [u8; 32],
    pub sponsor: [u8; 32],
    pub proposer: [u8; 32],
    pub package_digest: [u8; 32],
    pub expires_at: u64,
    pub epoch: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum State {
    Open,
    Adding,
    Added,
    Refused,
}

impl State {
    fn text(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Adding => "adding",
            Self::Added => "added",
            Self::Refused => "refused",
        }
    }
}

pub(crate) struct Proposal {
    pub binding: Binding,
    pub state: State,
    pub card: Option<Vec<u8>>,
    pub key_package: Option<AgentPackage>,
}

macro_rules! select {
    ($suffix:literal) => {
        concat!(
            "SELECT agent_key, sponsor, proposer, package_digest, expires_at, epoch,
                state, card, key_package, server_ref FROM agent_proposals ",
            $suffix
        )
    };
}

macro_rules! bound {
    ($sql:literal) => {
        concat!(
            $sql,
            " AND chat_id = ?1 AND agent_key = ?2 AND sponsor = ?3 AND proposer = ?4
                   AND package_digest = ?5 AND expires_at = ?6 AND epoch = ?7",
        )
    };
}

fn read(row: &Row<'_>) -> rusqlite::Result<Proposal> {
    let state = match row.get_ref(6)? {
        ValueRef::Text(b"open") => State::Open,
        ValueRef::Text(b"adding") => State::Adding,
        ValueRef::Text(b"added") => State::Added,
        ValueRef::Text(b"refused") => State::Refused,
        _ => return Err(rusqlite::Error::InvalidQuery),
    };
    let key_package = if let Some(bytes) = row.get(8)? {
        Some(AgentPackage {
            bytes,
            server_ref: row.get(9)?,
        })
    } else {
        None
    };
    Ok(Proposal {
        binding: Binding {
            agent_key: row.get(0)?,
            sponsor: row.get(1)?,
            proposer: row.get(2)?,
            package_digest: row.get(3)?,
            expires_at: row.get::<_, i64>(4)? as u64,
            epoch: row.get::<_, i64>(5)? as u64,
        },
        state,
        card: row.get(7)?,
        key_package,
    })
}

pub(crate) fn get(
    conn: &Connection,
    chat_id: &str,
    agent_key: &[u8; 32],
) -> Result<Option<Proposal>, StoreError> {
    Ok(conn
        .prepare_cached(select!("WHERE chat_id = ?1 AND agent_key = ?2"))?
        .query_row(params![chat_id, agent_key.as_slice()], read)
        .optional()?)
}

pub(crate) fn list(conn: &Connection, chat_id: &str) -> Result<Vec<Proposal>, StoreError> {
    let mut statement = conn.prepare_cached(select!("WHERE chat_id = ?1 ORDER BY agent_key"))?;
    let rows = statement.query_map([chat_id], read)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Record an authenticated remote Add, or stage checked local material before
/// queueing it on the originating device. Neither path installs a card. Only
/// a fresh package can reopen a settled row; the same package can only advance
/// an observed open proposal by the same device. A pending local add owns its
/// row until it settles, even if a sibling proposes another package.
pub(crate) fn propose(
    conn: &Connection,
    chat_id: &str,
    binding: &Binding,
    local: Option<&AgentPackage>,
) -> Result<bool, StoreError> {
    let mut statement = conn.prepare_cached(
        "INSERT INTO agent_proposals
            (chat_id, agent_key, sponsor, proposer, package_digest, expires_at, epoch,
             state, key_package, server_ref)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'open', ?8, ?9)
         ON CONFLICT(chat_id, agent_key) DO UPDATE SET
            proposer = excluded.proposer, package_digest = excluded.package_digest,
            expires_at = excluded.expires_at, epoch = excluded.epoch, state = 'open',
            card = CASE WHEN package_digest = excluded.package_digest THEN card END,
            key_package = excluded.key_package, server_ref = excluded.server_ref
         WHERE sponsor = excluded.sponsor AND epoch <= excluded.epoch
           AND (state IN ('added', 'refused') OR (state = 'open' AND key_package IS NULL))
           AND (package_digest != excluded.package_digest OR
                (state = 'open' AND proposer = excluded.proposer AND expires_at = excluded.expires_at
                 AND epoch < excluded.epoch AND excluded.key_package IS NULL))",
    )?;
    Ok(statement.execute(params![
        chat_id,
        binding.agent_key.as_slice(),
        binding.sponsor.as_slice(),
        binding.proposer.as_slice(),
        binding.package_digest.as_slice(),
        sql_uint(binding.expires_at)?,
        sql_uint(binding.epoch)?,
        local.map(|package| package.bytes.as_str()),
        local.map(|package| package.server_ref.as_str()),
    ])? == 1)
}

/// Attach already verified bytes from the exact proposing device's encrypted
/// disclosure. True means the proposal gained its first authenticated card.
pub(crate) fn attach_card(
    conn: &Connection,
    chat_id: &str,
    binding: &Binding,
    card: &[u8],
) -> Result<bool, StoreError> {
    update(
        conn,
        bound!("UPDATE agent_proposals SET card = ?8 WHERE state = 'open' AND card IS NULL"),
        chat_id,
        binding,
        [&card],
    )
}

/// Compare the complete binding and expected state in one write. In particular,
/// the caller can queue an Add only after winning Open → Adding in the same
/// transaction. Only a confirmed proposal on its originating device can win.
pub(crate) fn transition(
    conn: &Connection,
    chat_id: &str,
    binding: &Binding,
    from: State,
    to: State,
) -> Result<bool, StoreError> {
    let sql = match (from, to) {
        (State::Open, State::Adding) => bound!(
            "UPDATE agent_proposals SET state = ?9
             WHERE state = ?8 AND key_package IS NOT NULL AND card IS NOT NULL"
        ),
        (State::Open | State::Adding, State::Added | State::Refused) => bound!(
            "UPDATE agent_proposals SET state = ?9, key_package = NULL, server_ref = NULL
             WHERE state = ?8"
        ),
        _ => return Ok(false),
    };
    update(conn, sql, chat_id, binding, [&from.text(), &to.text()])
}

/// Only the exact failed admission owns this Adding row. Leave unrelated
/// and newer proposals alone; a new user request may now claim a fresh package.
pub(crate) fn fail_add(
    conn: &Connection,
    chat_id: &str,
    package: &AgentPackage,
    card: &[u8],
) -> Result<bool, StoreError> {
    let mut update = conn.prepare_cached(
        "UPDATE agent_proposals SET state = 'refused', key_package = NULL, server_ref = NULL
         WHERE chat_id = ?1 AND state = 'adding' AND key_package = ?2
             AND server_ref = ?3 AND card = ?4",
    )?;
    Ok(update.execute(params![chat_id, package.bytes, package.server_ref, card])? == 1)
}

/// Claim a local open proposal's next epoch exactly once, in the transaction
/// that queues the same package. Its earlier authenticated card stays bound
/// to that identical package and proposer, not to any other package.
pub(crate) fn replay(
    conn: &Connection,
    chat_id: &str,
    binding: &Binding,
    next_epoch: u64,
) -> Result<bool, StoreError> {
    if next_epoch <= binding.epoch {
        return Ok(false);
    }
    update(
        conn,
        bound!(
            "UPDATE agent_proposals SET epoch = ?8
             WHERE state = 'open' AND key_package IS NOT NULL"
        ),
        chat_id,
        binding,
        [&sql_uint(next_epoch)?],
    )
}

fn update<const N: usize>(
    conn: &Connection,
    sql: &str,
    chat_id: &str,
    binding: &Binding,
    extra: [&dyn ToSql; N],
) -> Result<bool, StoreError> {
    let params: [&dyn ToSql; 7] = [
        &chat_id,
        &binding.agent_key.as_slice(),
        &binding.sponsor.as_slice(),
        &binding.proposer.as_slice(),
        &binding.package_digest.as_slice(),
        &sql_uint(binding.expires_at)?,
        &sql_uint(binding.epoch)?,
    ];
    Ok(conn
        .prepare_cached(sql)?
        .execute(params_from_iter(params.into_iter().chain(extra)))?
        == 1)
}

/// The caller has authenticated `voter` as a human account in this chat, and
/// checked that the agent is the subject of a disclosed proposal or is present.
/// Linked devices share one answer, independent of packages and MLS epochs.
pub(crate) fn answer(
    conn: &Connection,
    chat_id: &str,
    agent_key: &[u8; 32],
    voter: &[u8; 32],
    allow: bool,
    sent_at: u64,
    event_id: &str,
) -> Result<bool, StoreError> {
    let mut statement = conn.prepare_cached(
        "INSERT INTO agent_consents (chat_id, agent_key, voter, allow, sent_at, event_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(chat_id, agent_key, voter) DO UPDATE SET
            allow = excluded.allow, sent_at = excluded.sent_at, event_id = excluded.event_id
         WHERE (excluded.sent_at, excluded.event_id) > (sent_at, event_id)",
    )?;
    Ok(statement.execute(params![
        chat_id,
        agent_key.as_slice(),
        voter.as_slice(),
        allow,
        sql_uint(sent_at)?,
        event_id,
    ])? == 1)
}

/// A new local answer supersedes this account's latest known answer even if
/// the local clock has not advanced since it was written.
pub(crate) fn next_answer_at(
    conn: &Connection,
    chat_id: &str,
    agent_key: &[u8; 32],
    voter: &[u8; 32],
    now: u64,
) -> Result<u64, StoreError> {
    let prior: Option<i64> = conn
        .prepare_cached(
            "SELECT sent_at FROM agent_consents WHERE chat_id = ?1 AND agent_key = ?2 AND voter = ?3",
        )?
        .query_row(
            params![chat_id, agent_key.as_slice(), voter.as_slice()],
            |row| row.get(0),
        )
        .optional()?;
    let stamp = now.max(prior.unwrap_or(0) as u64 + 1);
    sql_uint(stamp)?;
    Ok(stamp)
}

pub(crate) fn answers(
    conn: &Connection,
    chat_id: &str,
    agent_key: &[u8; 32],
) -> Result<HashMap<[u8; 32], bool>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT voter, allow FROM agent_consents WHERE chat_id = ?1 AND agent_key = ?2",
    )?;
    let rows = statement.query_map(params![chat_id, agent_key.as_slice()], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Applied only to an active agent holder, never to a proposal.
pub(crate) fn allowed(
    conn: &Connection,
    chat_id: &str,
    agent_key: &[u8; 32],
    voter: &[u8; 32],
) -> Result<bool, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT EXISTS (
            SELECT 1 FROM members m JOIN agent_consents c
              ON c.chat_id = m.chat_id AND c.agent_key = m.identity
            WHERE m.chat_id = ?1 AND m.identity = ?2 AND m.kind = 'agent' AND m.left_at IS NULL
              AND c.voter = ?3 AND c.allow = 1
        )",
    )?;
    Ok(statement.query_row(
        params![chat_id, agent_key.as_slice(), voter.as_slice()],
        |row| row.get(0),
    )?)
}

#[cfg(test)]
#[path = "agent_votes_tests.rs"]
mod tests;
