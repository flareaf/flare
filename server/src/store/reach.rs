//! Account-scoped contact grants (docs/guidelines/keys.md K3, K4;
//! ARCHITECTURE.md D4, §7). The slot is opaque, and so is its revocation:
//! the cell keeps ready, live or revoked, never whether a revocation was a
//! block or a removal. Revocation removes the grant from the claim path
//! but retains its generation.

use async_trait::async_trait;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use super::keys::{ContactTokenRow, insert_contact_token_tx};
use super::{SqliteStore, StoreError, StoreResult, require_live_device};
use crate::address::DeviceId;
use crate::auth::tokens::{ct_eq, sha256};
use crate::refusal;

/// Lifetime materialized slots for one account. Reading does not use quota.
pub const MAX_REACH_SLOTS: u32 = 10_000;
/// Lifetime selector allocations for managed mints, in addition to at most
/// one migrated legacy selector per slot.
const MAX_REACH_MINTS: u32 = 100_000;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ReachStatus {
    Ready,
    Live,
    Revoked,
}

impl ReachStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Live => "live",
            Self::Revoked => "revoked",
        }
    }
}

pub struct ReachState {
    pub generation: u64,
    pub status: ReachStatus,
    pub selector: Option<String>,
}

pub enum ReachAction {
    Mint {
        selector: String,
        secret_hash: [u8; 32],
    },
    Revoke,
    Reopen,
    RetireLegacy,
}

/// The single-device (F1) grant a slot retires: its selector and the hash
/// of its secret, so exactly that grant is retired.
pub struct LegacyGrant {
    pub selector: String,
    pub secret_hash: [u8; 32],
}

/// A change conditioned on the generation the device last read.
pub struct ReachChange {
    pub generation: u64,
    pub previous: Option<LegacyGrant>,
    pub action: ReachAction,
}

#[async_trait]
pub trait ReachStore: Send + Sync {
    /// `now` is the cell's clock, for the caller's liveness fence.
    async fn contact_reach_get(
        &self,
        device_id: &DeviceId,
        identity_key: [u8; 32],
        slot: [u8; 32],
        now: i64,
    ) -> StoreResult<ReachState>;

    /// Compare the generation before changing the slot or either token.
    /// `Conflict` means the mint selector is taken; `REACH_CHANGED` means
    /// the caller must read the slot before deciding whether to try again.
    async fn contact_reach_put(
        &self,
        device_id: &DeviceId,
        identity_key: [u8; 32],
        slot: [u8; 32],
        change: ReachChange,
        now: i64,
    ) -> StoreResult<ReachState>;
}

#[async_trait]
impl ReachStore for SqliteStore {
    async fn contact_reach_get(
        &self,
        device_id: &DeviceId,
        identity_key: [u8; 32],
        slot: [u8; 32],
        now: i64,
    ) -> StoreResult<ReachState> {
        let device_id = device_id.to_string();
        self.read(move |conn| {
            let state = get(conn, &identity_key, &slot)?;
            // A result read across revocation must not disclose a selector.
            require_live_device(conn, &device_id, now)?;
            Ok(state)
        })
        .await
    }

    async fn contact_reach_put(
        &self,
        device_id: &DeviceId,
        identity_key: [u8; 32],
        slot: [u8; 32],
        change: ReachChange,
        now: i64,
    ) -> StoreResult<ReachState> {
        let device_id = device_id.to_string();
        self.write(move |tx| {
            require_live_device(tx, &device_id, now)?;
            put(tx, identity_key, &slot, change)
        })
        .await
    }
}

fn get(conn: &Connection, identity_key: &[u8; 32], slot: &[u8; 32]) -> StoreResult<ReachState> {
    let sql = "SELECT generation, status, selector FROM contact_reach \
               WHERE identity_key = ?1 AND slot = ?2";
    let found = conn
        .query_row(sql, params![identity_key, slot], |row| {
            let status = match row.get_ref(1)? {
                ValueRef::Text(b"ready") => ReachStatus::Ready,
                ValueRef::Text(b"live") => ReachStatus::Live,
                ValueRef::Text(b"revoked") => ReachStatus::Revoked,
                _ => return Err(rusqlite::Error::InvalidQuery),
            };
            let generation: i64 = row.get(0)?;
            Ok(ReachState {
                generation: u64::try_from(generation)
                    .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, generation))?,
                status,
                selector: row.get(2)?,
            })
        })
        .optional()?;
    Ok(found.unwrap_or(ReachState {
        generation: 0,
        status: ReachStatus::Ready,
        selector: None,
    }))
}

fn put(
    tx: &Transaction<'_>,
    identity_key: [u8; 32],
    slot: &[u8; 32],
    change: ReachChange,
) -> StoreResult<ReachState> {
    let ReachChange {
        generation,
        previous,
        action,
    } = change;
    let current = get(tx, &identity_key, slot)?;
    let changed = StoreError::Refused(refusal::REACH_CHANGED);
    if current.generation != generation {
        return Err(changed);
    }
    if matches!(action, ReachAction::RetireLegacy) {
        let previous = previous.filter(|_| generation != 0).ok_or(changed)?;
        if let Some(commitment) = retire_legacy_tx(tx, &identity_key, slot, &previous)?.bind {
            bind_legacy_tx(tx, &identity_key, slot, commitment)?;
        }
        return Ok(current);
    }
    if generation != 0 && previous.is_some() {
        return Err(changed);
    }

    use ReachStatus::{Live, Ready, Revoked};
    let revoking = matches!(action, ReachAction::Revoke);
    let (status, mint) = match (current.status, action) {
        (
            Ready,
            ReachAction::Mint {
                selector,
                secret_hash,
            },
        ) => (
            Live,
            Some(ContactTokenRow {
                selector,
                secret_hash,
                identity_key,
                once: false,
                expires_at: None,
            }),
        ),
        // A revoke always advances, so an acknowledged one is ordered
        // against a concurrent reopen of the view it replaced.
        (Ready | Live | Revoked, ReachAction::Revoke) => (Revoked, None),
        (Revoked, ReachAction::Reopen) => (Ready, None),
        _ => return Err(changed),
    };
    // Retire first: a revocation that deletes a real older grant takes no
    // slot, so revoking an existing grant never fails on capacity (K3).
    let retired = match &previous {
        Some(previous) => retire_legacy_tx(tx, &identity_key, slot, previous)?,
        None => Retired::default(),
    };
    let new_slot = generation == 0 && !(revoking && retired.deleted);
    if new_slot || mint.is_some() {
        take_capacity_tx(tx, &identity_key, new_slot, mint.is_some())?;
    }
    let selector = if let Some(token) = mint {
        // A mint selector a retirement just reserved is taken too.
        let commitment = insert_contact_token_tx(tx, &token)?;
        remember_selector_tx(tx, commitment)?;
        Some(token.selector)
    } else {
        None
    };
    let generation = generation.checked_add(1).ok_or_else(super::invalid)?;
    let stored = i64::try_from(generation).map_err(|_| super::invalid())?;
    let sql = "INSERT INTO contact_reach (identity_key, slot, generation, status, selector) \
               VALUES (?1, ?2, ?3, ?4, ?5) \
               ON CONFLICT (identity_key, slot) DO UPDATE SET \
                   generation = excluded.generation, status = excluded.status, \
                   selector = excluded.selector";
    tx.execute(
        sql,
        params![identity_key, slot, stored, status.as_str(), selector],
    )?;
    if let Some(selector) = current.selector {
        tx.execute("DELETE FROM contact_tokens WHERE selector = ?1", [selector])?;
    }
    if let Some(commitment) = retired.bind {
        bind_legacy_tx(tx, &identity_key, slot, commitment)?;
    }
    Ok(ReachState {
        generation,
        status,
        selector,
    })
}

fn take_capacity_tx(
    tx: &Transaction<'_>,
    identity_key: &[u8; 32],
    new_slot: bool,
    minting: bool,
) -> StoreResult<()> {
    let sql = "INSERT INTO contact_reach_usage (identity_key, slots, minted) VALUES (?1, ?2, ?3) \
               ON CONFLICT (identity_key) DO UPDATE SET \
                   slots = slots + excluded.slots, minted = minted + excluded.minted \
               WHERE slots + excluded.slots <= ?4 AND minted + excluded.minted <= ?5";
    let changed = tx.execute(
        sql,
        params![
            identity_key,
            new_slot,
            minting,
            MAX_REACH_SLOTS,
            MAX_REACH_MINTS
        ],
    )?;
    if changed == 0 {
        return Err(StoreError::Refused(refusal::REACH_CAPACITY));
    }
    Ok(())
}

fn remember_selector_tx(tx: &Transaction<'_>, commitment: [u8; 32]) -> StoreResult<()> {
    let sql = "INSERT INTO reach_selector_commitments (commitment) VALUES (?1)";
    tx.execute(sql, [commitment])?;
    Ok(())
}

/// What retiring an older grant did.
#[derive(Default)]
struct Retired {
    /// The commitment to bind to the slot once its row is written.
    bind: Option<[u8; 32]>,
    /// Whether a real grant was deleted.
    deleted: bool,
}

/// Retires exactly the account's older grant `previous` (K4): a `many`
/// token of this account with no expiry, bound to no slot, whose hash
/// matches, is deleted and its selector reserved. A token of this account
/// with that hash that is anything else stays live, and the change is
/// refused. Otherwise the named grant is not this account's live grant:
/// no token yet (its registration has not arrived), a token with another
/// secret, or another account's token. Its selector is reserved and bound
/// anyway, any live token left alone, so the named grant can never be
/// registered again.
fn retire_legacy_tx(
    tx: &Transaction<'_>,
    identity_key: &[u8; 32],
    slot: &[u8; 32],
    previous: &LegacyGrant,
) -> StoreResult<Retired> {
    let sql = "SELECT legacy_commitment FROM contact_reach WHERE identity_key = ?1 AND slot = ?2";
    let bound: Option<[u8; 32]> = tx
        .query_row(sql, params![identity_key, slot], |row| row.get(0))
        .optional()?
        .flatten();
    let commitment = sha256(previous.selector.as_bytes());
    if let Some(bound) = bound {
        return if ct_eq(&bound, &commitment) {
            Ok(Retired::default())
        } else {
            Err(StoreError::Refused(refusal::REACH_CHANGED))
        };
    }
    let sql = "SELECT identity_key, secret_hash, uses = 'many' AND expires_at IS NULL \
                   AND NOT EXISTS (SELECT 1 FROM contact_reach WHERE selector = ?1) \
               FROM contact_tokens WHERE selector = ?1";
    let token: Option<([u8; 32], [u8; 32], bool)> = tx
        .query_row(sql, [&previous.selector], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .optional()?;
    let Some((owner, secret_hash, unbound_many)) = token else {
        return fence_tx(tx, commitment);
    };
    if !ct_eq(&owner, identity_key) || !ct_eq(&secret_hash, &previous.secret_hash) {
        return fence_tx(tx, commitment);
    }
    if !unbound_many {
        // Answered as `selector_taken`, like a mint's colliding selector.
        return Err(StoreError::Conflict);
    }
    tx.execute(
        "DELETE FROM contact_tokens WHERE selector = ?1",
        [&previous.selector],
    )?;
    remember_selector_tx(tx, commitment)?;
    Ok(Retired {
        bind: Some(commitment),
        deleted: true,
    })
}

/// Reserves a selector whose named grant is not live for this account; a
/// minted or retired selector is reserved already.
fn fence_tx(tx: &Transaction<'_>, commitment: [u8; 32]) -> StoreResult<Retired> {
    let sql = "INSERT OR IGNORE INTO reach_selector_commitments (commitment) VALUES (?1)";
    tx.execute(sql, [commitment])?;
    Ok(Retired {
        bind: Some(commitment),
        deleted: false,
    })
}

fn bind_legacy_tx(
    tx: &Transaction<'_>,
    identity_key: &[u8; 32],
    slot: &[u8; 32],
    commitment: [u8; 32],
) -> StoreResult<()> {
    let sql = "UPDATE contact_reach SET legacy_commitment = ?3 \
               WHERE identity_key = ?1 AND slot = ?2";
    tx.execute(sql, params![identity_key, slot, commitment])?;
    Ok(())
}

/// The normal token DELETE can revoke a managed token too: its slot is
/// revoked at the next generation, for every device of the account. Drop
/// the association first so the token can be deleted in the same
/// transaction.
pub(super) fn delete_contact_token_tx(
    tx: &Transaction<'_>,
    identity_key: &[u8; 32],
    selector: &str,
) -> StoreResult<()> {
    let sql = "UPDATE contact_reach SET generation = generation + 1, status = 'revoked', \
               selector = NULL WHERE identity_key = ?1 AND selector = ?2";
    tx.execute(sql, params![identity_key, selector])?;
    let sql = "DELETE FROM contact_tokens WHERE selector = ?1 AND identity_key = ?2";
    tx.execute(sql, params![selector, identity_key])?;
    Ok(())
}
