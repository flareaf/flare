//! OAuth grants in the agent's SQLCipher store (docs/guidelines/envelopes.md
//! E2; agents.md A2–A4; RFC 7636, RFC 7009, RFC 8707).

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use subtle::ConstantTimeEq;

use super::{StoreError, sql_uint};

pub(super) const MIGRATION: &str = "CREATE TABLE oauth_codes (
    code_hash BLOB PRIMARY KEY CHECK (length(code_hash) = 32),
    agent_id TEXT NOT NULL,
    client_id TEXT NOT NULL,
    resource TEXT NOT NULL,
    redirect_uri TEXT NOT NULL,
    challenge BLOB NOT NULL CHECK (length(challenge) = 32),
    expires_at INTEGER NOT NULL
) WITHOUT ROWID, STRICT;
CREATE TABLE oauth_tokens (
    token_hash BLOB PRIMARY KEY CHECK (length(token_hash) = 32),
    agent_id TEXT NOT NULL,
    client_id TEXT NOT NULL,
    resource TEXT NOT NULL,
    family TEXT NOT NULL,
    access_until INTEGER,
    rotated INTEGER NOT NULL DEFAULT 0 CHECK (rotated IN (0, 1)),
    CHECK (rotated = 0 OR access_until IS NULL)
) WITHOUT ROWID, STRICT;
CREATE INDEX oauth_families ON oauth_tokens (family);
CREATE INDEX oauth_access_expiry ON oauth_tokens (access_until) WHERE access_until IS NOT NULL;
CREATE TABLE oauth_usage (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    client TEXT NOT NULL,
    last_used INTEGER NOT NULL,
    told_at INTEGER NOT NULL
) STRICT;";

#[derive(Clone, Copy)]
pub(crate) struct Audience<'a> {
    pub agent_id: &'a str,
    pub resource: &'a str,
}

#[derive(Clone, Copy)]
pub(crate) struct Client<'a> {
    pub audience: Audience<'a>,
    pub id: &'a str,
}

pub(crate) struct Code<'a> {
    pub hash: [u8; 32],
    pub redirect_uri: &'a str,
    pub challenge: [u8; 32],
}

pub(crate) struct NewTokens {
    pub access_hash: [u8; 32],
    pub refresh_hash: [u8; 32],
    pub access_until: u64,
}

/// Take the writer lock before reading a code or refresh token. A competing
/// rotation must see the spent predecessor, even on another connection.
pub(crate) fn write<T>(
    conn: &Connection,
    work: impl FnOnce(&Transaction<'_>) -> Result<T, StoreError>,
) -> Result<T, StoreError> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let result = work(&tx)?;
    tx.commit()?;
    Ok(result)
}

pub(crate) fn save_code(
    conn: &Connection,
    client: Client<'_>,
    code: Code<'_>,
    now: u64,
    expires_at: u64,
) -> Result<(), StoreError> {
    write(conn, |tx| {
        tx.execute(
            "DELETE FROM oauth_codes WHERE expires_at <= ?1",
            [sql_uint(now)?],
        )?;
        tx.execute(
            "INSERT INTO oauth_codes
                 (code_hash, agent_id, client_id, resource, redirect_uri, challenge, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                code.hash.as_slice(),
                client.audience.agent_id,
                client.id,
                client.audience.resource,
                code.redirect_uri,
                code.challenge.as_slice(),
                sql_uint(expires_at)?
            ],
        )?;
        Ok(())
    })
}

/// The submitted code's `challenge` is the S256 proof computed from the verifier.
pub(crate) fn consume_code(
    tx: &Transaction<'_>,
    client: Client<'_>,
    code: Code<'_>,
    now: u64,
) -> Result<bool, StoreError> {
    let expected: Option<[u8; 32]> = tx
        .query_row(
            "SELECT challenge FROM oauth_codes
             WHERE code_hash = ?1 AND agent_id = ?2 AND client_id = ?3 AND resource = ?4
               AND redirect_uri = ?5 AND expires_at > ?6",
            params![
                code.hash.as_slice(),
                client.audience.agent_id,
                client.id,
                client.audience.resource,
                code.redirect_uri,
                sql_uint(now)?
            ],
            |row| row.get(0),
        )
        .optional()?;
    if !bool::from(expected.unwrap_or_default().ct_eq(&code.challenge)) || expected.is_none() {
        return Ok(false);
    }
    tx.execute(
        "DELETE FROM oauth_codes WHERE code_hash = ?1",
        [code.hash.as_slice()],
    )?;
    Ok(true)
}

pub(crate) fn issue(
    tx: &Transaction<'_>,
    client: Client<'_>,
    family: &str,
    tokens: NewTokens,
    now: u64,
) -> Result<(), StoreError> {
    tx.execute(
        "DELETE FROM oauth_tokens WHERE access_until <= ?1",
        [sql_uint(now)?],
    )?;
    // NULL access_until identifies a refresh token. Its only time limit is
    // the live signed credential, checked before any request reaches here.
    tx.execute(
        "INSERT INTO oauth_tokens (token_hash, agent_id, client_id, resource, family, access_until)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6), (?7, ?2, ?3, ?4, ?5, NULL)",
        params![
            tokens.access_hash.as_slice(),
            client.audience.agent_id,
            client.id,
            client.audience.resource,
            family,
            sql_uint(tokens.access_until)?,
            tokens.refresh_hash.as_slice()
        ],
    )?;
    Ok(())
}

pub(crate) fn rotate(
    tx: &Transaction<'_>,
    client: Client<'_>,
    hash: &[u8; 32],
) -> Result<Option<String>, StoreError> {
    let entry: Option<(String, bool)> = tx
        .query_row(
            "SELECT family, rotated FROM oauth_tokens
             WHERE token_hash = ?1 AND agent_id = ?2 AND client_id = ?3 AND resource = ?4
               AND access_until IS NULL",
            params![
                hash.as_slice(),
                client.audience.agent_id,
                client.id,
                client.audience.resource
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((family, rotated)) = entry else {
        return Ok(None);
    };
    if rotated {
        tx.execute("DELETE FROM oauth_tokens WHERE family = ?1", [&family])?;
        // Commit the deletion even though the grant is rejected.
        return Ok(None);
    }
    tx.execute(
        "UPDATE oauth_tokens SET rotated = 1 WHERE token_hash = ?1",
        [hash.as_slice()],
    )?;
    Ok(Some(family))
}

pub(crate) fn check(
    conn: &Connection,
    audience: Audience<'_>,
    hash: &[u8; 32],
    now: u64,
) -> Result<Option<(String, String)>, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT client_id, family FROM oauth_tokens
             WHERE token_hash = ?1 AND agent_id = ?2 AND resource = ?3 AND access_until > ?4",
        )?
        .query_row(
            params![
                hash.as_slice(),
                audience.agent_id,
                audience.resource,
                sql_uint(now)?
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}

pub(crate) fn revoke(
    conn: &Connection,
    client: Client<'_>,
    hash: &[u8; 32],
    now: u64,
) -> Result<(), StoreError> {
    conn.execute(
        "DELETE FROM oauth_tokens WHERE family = (
             SELECT family FROM oauth_tokens
             WHERE token_hash = ?1 AND agent_id = ?2 AND client_id = ?3 AND resource = ?4
               AND (access_until IS NULL OR access_until > ?5)
         )",
        params![
            hash.as_slice(),
            client.audience.agent_id,
            client.id,
            client.audience.resource,
            sql_uint(now)?
        ],
    )?;
    Ok(())
}

/// Gate a queued app status after the request's initial authorization.
pub(crate) fn has_live_client(
    conn: &Connection,
    client_id: &str,
    now: u64,
) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT EXISTS (
                 SELECT 1 FROM oauth_tokens WHERE client_id = ?1 AND access_until > ?2
             )",
        )?
        .query_row(params![client_id, sql_uint(now)?], |row| row.get(0))?)
}

pub(crate) fn live_families(
    conn: &Connection,
    audience: Audience<'_>,
) -> Result<std::collections::HashSet<String>, StoreError> {
    let mut rows = conn.prepare_cached(
        "SELECT family FROM oauth_tokens WHERE agent_id = ?1 AND resource = ?2
           AND access_until IS NULL AND rotated = 0",
    )?;
    let live = rows.query_map(params![audience.agent_id, audience.resource], |row| {
        row.get(0)
    })?;
    Ok(live.collect::<Result<_, _>>()?)
}

/// Call in the same transaction as queueing the status after a true result.
pub(crate) fn record_usage(
    conn: &Connection,
    client: &str,
    now: u64,
    force: bool,
) -> Result<bool, StoreError> {
    const INTERVAL: i64 = 10 * 60;
    let now = sql_uint(now)?;
    let changed = conn
        .prepare_cached(
            "INSERT INTO oauth_usage (singleton, client, last_used, told_at) VALUES (1, ?1, ?2, ?2)
             ON CONFLICT (singleton) DO UPDATE SET client = excluded.client,
                 last_used = MAX(oauth_usage.last_used, excluded.last_used),
                 told_at = excluded.told_at
             WHERE ?3 OR oauth_usage.client <> excluded.client OR excluded.told_at - told_at >= ?4",
        )?
        .execute(params![client, now, force, INTERVAL])?;
    if changed == 0 {
        conn.prepare_cached(
            "UPDATE oauth_usage SET last_used = ?1 WHERE singleton = 1 AND last_used < ?1",
        )?
        .execute([now])?;
    }
    Ok(changed != 0)
}

/// Clear in the caller's sponsor sign-out or local revocation transaction.
pub(crate) fn clear(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch(
        "DELETE FROM oauth_codes; DELETE FROM oauth_tokens; DELETE FROM oauth_usage",
    )?;
    Ok(())
}

#[cfg(test)]
mod tests;
