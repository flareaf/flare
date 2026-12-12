//! Contact data that may travel inside one account's group. Local manual
//! verification and the signed cell's reach authority never do (E2, K3).

use rusqlite::{Connection, OptionalExtension, Row, params};

use super::StoreError;
use crate::codec::b64url;
use crate::contacts::member_id;
use crate::content::{SyncBlock, SyncContact};
use crate::store::account::{self, Account};
use crate::tokens::ContactToken;

const SELECT: &str = "SELECT identity, name, reach, reach_generation, removed, blocked, id,
    CASE WHEN removed OR blocked THEN restriction_generation ELSE mine_generation END,
    handle_hint FROM contacts";

pub(crate) fn bounded_token(token: &str) -> Option<&str> {
    (token.len() <= 512).then_some(token)
}

pub(crate) fn accepted_token<'a>(account: &Account, text: &'a str) -> Option<&'a str> {
    let token = ContactToken::parse(bounded_token(text)?)?;
    (token.host == account.cell_host || account.cells.contains(&token.host)).then_some(text)
}

fn projection(row: &Row<'_>) -> rusqlite::Result<(SyncContact, SyncBlock)> {
    let identity: [u8; 32] = row.get(0)?;
    let key = b64url(&identity);
    let removed = row.get(4)?;
    let grant_generation = row.get::<_, i64>(7)? as u64;
    Ok((
        SyncContact {
            identity_key: key.clone(),
            name: if removed { None } else { row.get(1)? },
            handle_hint: if removed { None } else { row.get(8)? },
            reach_for_me: if removed {
                None
            } else {
                row.get::<_, Option<String>>(2)?
                    .filter(|token| bounded_token(token).is_some())
            },
            reach_generation: if removed {
                0
            } else {
                row.get::<_, i64>(3)? as u64
            },
            grant_generation,
            removed,
        },
        SyncBlock {
            identity_key: key,
            blocked: !removed && row.get::<_, bool>(5)?,
            grant_generation,
        },
    ))
}

pub(crate) fn project(
    conn: &Connection,
    peer: &[u8; 32],
) -> Result<Option<(SyncContact, SyncBlock)>, StoreError> {
    Ok(conn
        .prepare_cached(&format!("{SELECT} WHERE identity = ?1"))?
        .query_row([peer], projection)
        .optional()?)
}

pub(crate) fn page(
    conn: &Connection,
    after: &str,
    limit: usize,
) -> Result<Vec<(String, SyncContact, SyncBlock)>, StoreError> {
    let mut statement = conn.prepare_cached(&format!(
        "{SELECT} WHERE id > ?1
         AND (name IS NOT NULL OR chat_id IS NOT NULL OR reach IS NOT NULL OR removed OR blocked)
         ORDER BY id LIMIT ?2"
    ))?;
    let rows = statement.query_map(params![after, limit as i64], |row| {
        let (contact, blocked) = projection(row)?;
        Ok((row.get(6)?, contact, blocked))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// A sibling may introduce a contact or a hint, not a block/grant decision.
/// A generation-zero token is only a seed for a contact with no token yet.
pub(crate) fn merge(
    conn: &Connection,
    peer: &[u8; 32],
    name: Option<&str>,
    reach: Option<(&str, i64)>,
    at: i64,
    replace_name: bool,
) -> Result<bool, StoreError> {
    let mut changed = conn.execute(
        "INSERT INTO contacts(id, identity, name, created_at, reach_suspended) VALUES (?1, ?2, ?3, ?4, 1)
         ON CONFLICT(identity) DO UPDATE SET name = excluded.name
         WHERE contacts.removed = 0 AND excluded.name IS NOT NULL AND contacts.name IS NOT excluded.name
           AND (contacts.name IS NULL OR ?5)",
        params![member_id(peer), peer, name, at, replace_name],
    )? != 0;
    if let Some((token, generation)) = reach {
        changed |= conn.execute(
            "UPDATE contacts SET reach = ?2, reach_generation = ?3,
                reach_suspended = CASE WHEN reach IS NULL AND mine_generation = 0
                                       THEN 1 ELSE reach_suspended END
             WHERE identity = ?1 AND removed = 0
             AND (reach_generation < ?3 OR (reach_generation = 0 AND ?3 = 0 AND reach IS NULL))",
            params![peer, token, generation],
        )? != 0;
    }
    Ok(changed)
}

pub(crate) enum GrantHint {
    Check,
    Block,
    Remove,
}

pub(crate) fn check_grant(
    conn: &Connection,
    peer: &[u8; 32],
    generation: u64,
    hint: GrantHint,
    at: i64,
) -> Result<bool, StoreError> {
    let Ok(generation) = i64::try_from(generation) else {
        return Ok(false);
    };
    // A hint may suspend use, not set the local block/removal or reopen a
    // grant. Only a versioned removal is kept, for an exact signed match.
    let changed = match hint {
        GrantHint::Check => conn.execute(
            "UPDATE contacts SET reach_dirty = reach_dirty + 1
             WHERE identity = ?1 AND (?2 = 0 OR mine_generation < ?2)",
            params![peer, generation],
        )?,
        GrantHint::Block | GrantHint::Remove => {
            let removal =
                (generation != 0 && matches!(hint, GrantHint::Remove)).then_some(generation);
            conn.execute(
                "INSERT INTO contacts (id, identity, created_at, reach_dirty, reach_suspended, removal_hint)
                 VALUES (?1, ?2, ?3, 1, 1, ?5)
                 ON CONFLICT (identity) DO UPDATE SET reach_dirty = contacts.reach_dirty + 1,
                     reach_suspended = 1, removal_hint = coalesce(?5, contacts.removal_hint)
                 WHERE (?4 = 0 OR contacts.mine_generation <= ?4)
                   AND (?5 IS NULL OR contacts.removal_hint IS NULL OR contacts.removal_hint < ?5)",
                params![member_id(peer), peer, at, generation, removal],
            )?
        }
    };
    Ok(changed != 0)
}

/// An archive can fill missing received reach, but is neither a live peer
/// update nor evidence about our slot. Retain it outside both projections.
pub(crate) fn stage_history_reach(
    conn: &Connection,
    peer: &[u8; 32],
    token: &str,
    generation: i64,
    grant_generation: i64,
) -> Result<bool, StoreError> {
    Ok(conn.execute(
        "INSERT INTO history_contact_reach (contact_id, token, reach_generation, grant_generation)
         SELECT id, ?2, ?3, ?4 FROM contacts
         WHERE identity = ?1 AND NOT removed AND NOT blocked AND reach_pending IS NULL
           AND reach IS NULL AND reach_generation < ?3 AND mine_generation <= ?4
         ON CONFLICT (contact_id) DO NOTHING",
        params![peer, token, generation, grant_generation],
    )? != 0)
}

/// Consume only the candidate covered by this signed check. A newer hint
/// or archive import increments the ticket, even while HTTPS is in flight.
pub(crate) fn settle_check(
    conn: &Connection,
    id: &str,
    seen: i64,
    usable_grant: Option<u64>,
) -> Result<bool, StoreError> {
    let candidate: Option<(String, i64, i64)> = conn
        .query_row(
            "DELETE FROM history_contact_reach WHERE contact_id = ?1
             AND EXISTS (SELECT 1 FROM contacts WHERE id = ?1 AND reach_dirty = ?2)
             RETURNING token, reach_generation, grant_generation",
            params![id, seen],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let applied = if let Some((token, generation, grant_generation)) = candidate
        && usable_grant.and_then(|version| i64::try_from(version).ok()) == Some(grant_generation)
        && account::get(conn)?.is_some_and(|account| accepted_token(&account, &token).is_some())
    {
        conn.execute(
            "UPDATE contacts SET reach = ?2, reach_generation = ?3
             WHERE id = ?1 AND NOT blocked AND NOT removed AND reach_pending IS NULL
               AND reach IS NULL AND reach_generation < ?3 AND mine_generation = ?4",
            params![id, token, generation, grant_generation],
        )? != 0
    } else {
        false
    };
    Ok(clear_check(conn, id, seen)? || applied)
}

pub(crate) fn clear_check(conn: &Connection, id: &str, seen: i64) -> Result<bool, StoreError> {
    let visible = conn.query_row(
        "SELECT reach_suspended AND NOT blocked AND NOT removed FROM contacts WHERE id = ?1 AND reach_dirty = ?2",
        params![id, seen], |row| row.get(0)
    ).optional()?.unwrap_or(false);
    conn.execute(
        "UPDATE contacts SET reach_dirty = 0, reach_suspended = 0 WHERE id = ?1 AND reach_dirty = ?2",
        params![id, seen],
    )?;
    Ok(visible)
}
