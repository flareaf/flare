//! Key packages and contact tokens (docs/guidelines/keys.md K3, K4, K11,
//! K12; ARCHITECTURE.md D4): a key package is handed out once, to whoever
//! holds a contact token of its account or signs as one of that account's
//! own devices, and serves one welcome. An ordinary package is handed out
//! for 56 days after its upload and then deleted. Finding a package and
//! marking it are one transaction. Of a token the server holds the hash of
//! the secret half, never the secret, and only for as long as the token can
//! be used.

use async_trait::async_trait;
use rusqlite::{OptionalExtension, Transaction, params};

pub use self::tokens::ContactTokenRow;
use self::tokens::get_token;
pub(super) use self::tokens::insert_contact_token_tx;
use super::accounts::live_devices_tx;
use super::{SqliteStore, StoreError, StoreResult, require_live_device};
use crate::address::DeviceId;
use crate::auth::tokens::ct_eq;

mod tokens;

/// A key package as it is stored: its reference, then its bytes. The server
/// never reads the bytes.
pub type KeyPackage = (String, Vec<u8>);

/// The most key packages a device can have waiting to be handed out:
/// fresh ordinary ones, unclaimed.
pub const MAX_WAITING: i64 = 500;

/// How many days after its upload an ordinary key package is handed out
/// (K12): OpenMLS makes a package good for 84, and the rest is margin for a
/// client's clock.
pub const PACKAGE_FRESH_DAYS: i64 = 56;

/// The upload time at or before which an ordinary package is stale at
/// `now`.
pub fn stale_at(now: i64) -> i64 {
    now - PACKAGE_FRESH_DAYS * 86_400
}

#[async_trait]
pub trait KeyStore: Send + Sync {
    /// Stores a device's key packages at `now`. One the server already
    /// holds is left as it is, claimed or not, and keeps its first upload's
    /// age. A new last-resort package replaces the device's previous one.
    /// Returns how many fresh ordinary packages wait after it. `Conflict`,
    /// with nothing stored, when the device would have more than
    /// [`MAX_WAITING`] waiting.
    async fn key_packages_put(
        &self,
        device_id: DeviceId,
        packages: Vec<KeyPackage>,
        last_resort: Option<KeyPackage>,
        now: i64,
    ) -> StoreResult<u32>;

    /// `Conflict` when the selector is taken. `now` is the cell's clock.
    async fn contact_token_put(
        &self,
        device_id: &DeviceId,
        row: ContactTokenRow,
        now: i64,
    ) -> StoreResult<()>;

    /// The token with this selector. One that has ended is still returned
    /// until the sweeper deletes it.
    async fn contact_token_get(&self, selector: String) -> StoreResult<Option<ContactTokenRow>>;

    /// Deletes the account's token; absent and foreign selectors are no-ops.
    /// A managed selector's slot is revoked at its next generation.
    async fn contact_token_delete(
        &self,
        device_id: &DeviceId,
        selector: String,
        identity_key: [u8; 32],
        now: i64,
    ) -> StoreResult<()>;

    /// Deletes every token that has ended and returns how many.
    async fn contact_tokens_expire(&self, now: i64) -> StoreResult<u64>;

    /// Deletes every key package claimed at or before `claimed_cutoff` and
    /// every ordinary one nobody claimed that was uploaded at or before
    /// `stale_cutoff`, and returns how many. A last-resort package stays.
    async fn key_packages_expire(&self, claimed_cutoff: i64, stale_cutoff: i64)
    -> StoreResult<u64>;

    /// The identity key of the token's account and one key package for each
    /// of its devices, each marked so it is not handed out again. The token
    /// is the row with this selector and this secret hash, read in the same
    /// transaction: what the caller proved earlier is not relied on. A
    /// `once` token that handed something out is deleted. `NotFound` when
    /// there is no such token or it has ended.
    async fn key_packages_claim(
        &self,
        selector: String,
        secret_hash: [u8; 32],
        now: i64,
    ) -> StoreResult<([u8; 32], Vec<Vec<u8>>)>;

    /// The same for the account's own devices other than `except`, then
    /// for each agent it sponsors that is neither revoked nor ended, with
    /// no token read or spent.
    async fn key_packages_claim_own(
        &self,
        identity_key: [u8; 32],
        except: DeviceId,
        now: i64,
    ) -> StoreResult<Vec<Vec<u8>>>;
}

/// What `last_resort` is for a last resort that was replaced while a claim
/// of it may still be welcomed: never handed out again, it serves its
/// tickets and is swept with the last of them (K11).
const RETIRED: i64 = 2;

/// Stores key packages for a device at `now`, in the caller's transaction.
pub(crate) fn insert_packages_tx(
    tx: &Transaction<'_>,
    device_id: &DeviceId,
    packages: &[KeyPackage],
    last_resort: Option<&KeyPackage>,
    now: i64,
) -> StoreResult<()> {
    let device_id = device_id.to_string();
    if let Some((reference, bytes)) = last_resort {
        // The last resort it replaces is kept while a claim of it can still
        // be welcomed: its claimed time is that of its newest ticket.
        let sql = "UPDATE key_packages SET last_resort = ?3, bytes = x'', claimed_at = \
                   (SELECT MAX(claimed_at) FROM welcome_tickets t WHERE t.ref = key_packages.ref) \
                   WHERE device_id = ?1 AND last_resort = 1 AND ref <> ?2 \
                   AND EXISTS (SELECT 1 FROM welcome_tickets t WHERE t.ref = key_packages.ref)";
        tx.execute(sql, params![device_id, reference, RETIRED])?;
        let sql = "DELETE FROM key_packages WHERE device_id = ?1 AND last_resort = 1 AND ref <> ?2";
        tx.execute(sql, params![device_id, reference])?;
        // A package the device published before as an ordinary one becomes
        // its last resort, with its bytes again if it had been handed out,
        // and the claim that handed it out keeps its welcome as a ticket;
        // another device's row is never touched.
        let sql = "INSERT INTO welcome_tickets (ref, claimed_at) SELECT ref, claimed_at \
                   FROM key_packages WHERE ref = ?1 AND device_id = ?2 \
                   AND last_resort = 0 AND claimed_at IS NOT NULL";
        tx.execute(sql, params![reference, device_id])?;
        let sql = "INSERT INTO key_packages (ref, device_id, bytes, last_resort, published_at) \
                   VALUES (?1, ?2, ?3, 1, ?4) ON CONFLICT (ref) DO UPDATE \
                   SET last_resort = 1, bytes = excluded.bytes, claimed_at = NULL, \
                   published_at = excluded.published_at WHERE device_id = excluded.device_id";
        tx.execute(sql, params![reference, device_id, bytes, now])?;
    }
    let sql = "INSERT OR IGNORE INTO key_packages (ref, device_id, bytes, published_at) \
               VALUES (?1, ?2, ?3, ?4)";
    let mut insert = tx.prepare(sql)?;
    for (reference, bytes) in packages {
        insert.execute(params![reference, device_id, bytes, now])?;
    }
    Ok(())
}

/// One key package for each device, oldest first, each marked claimed in
/// this transaction and its bytes dropped: the row stays for a welcome to
/// name, and the server has no further use for the package. An ordinary
/// package past `PACKAGE_FRESH_DAYS` is never handed out (K12). A device
/// whose fresh packages are gone gives its last-resort one, whatever its
/// age, which is kept whole, and leaves a ticket for the one welcome it may
/// serve (K11); a device with nothing is skipped.
fn claim_for_devices_tx(
    tx: &Transaction<'_>,
    devices: &[String],
    now: i64,
) -> StoreResult<Vec<Vec<u8>>> {
    let free = "SELECT ref, bytes FROM key_packages WHERE device_id = ?1 AND last_resort = 0 \
                AND claimed_at IS NULL AND published_at > ?2 ORDER BY rowid LIMIT 1";
    let last = "SELECT ref, bytes FROM key_packages WHERE device_id = ?1 AND last_resort = 1";
    let mut out = Vec::with_capacity(devices.len());
    for device_id in devices {
        let found: Option<KeyPackage> = tx
            .query_row(free, params![device_id, stale_at(now)], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?;
        if let Some((reference, bytes)) = found {
            let sql = "UPDATE key_packages SET claimed_at = ?1, bytes = x'' WHERE ref = ?2";
            tx.execute(sql, params![now, reference])?;
            out.push(bytes);
            continue;
        }
        let found: Option<KeyPackage> = tx
            .query_row(last, [device_id], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        if let Some((reference, bytes)) = found {
            let sql = "INSERT INTO welcome_tickets (ref, claimed_at) VALUES (?1, ?2)";
            tx.execute(sql, params![reference, now])?;
            out.push(bytes);
        }
    }
    Ok(out)
}

/// Uses up what lets a welcome name `reference` (K11): an ordinary claimed
/// package's row, or one ticket of a last-resort package. False when there
/// is nothing to use up: the package was never handed out, or a welcome has
/// used it already.
pub(crate) fn use_for_welcome_tx(tx: &Transaction<'_>, reference: &str) -> StoreResult<bool> {
    let sql = "SELECT last_resort FROM key_packages WHERE ref = ?1";
    let last_resort: Option<i64> = tx
        .query_row(sql, [reference], |row| row.get(0))
        .optional()?;
    let sql = match last_resort {
        None => return Ok(false),
        Some(0) => "DELETE FROM key_packages WHERE ref = ?1 AND claimed_at IS NOT NULL",
        Some(_) => {
            "DELETE FROM welcome_tickets WHERE rowid = (SELECT rowid FROM welcome_tickets \
             WHERE ref = ?1 ORDER BY claimed_at LIMIT 1)"
        }
    };
    Ok(tx.execute(sql, [reference])? > 0)
}

#[async_trait]
impl KeyStore for SqliteStore {
    async fn key_packages_put(
        &self,
        device_id: DeviceId,
        packages: Vec<KeyPackage>,
        last_resort: Option<KeyPackage>,
        now: i64,
    ) -> StoreResult<u32> {
        self.write(move |tx| {
            insert_packages_tx(tx, &device_id, &packages, last_resort.as_ref(), now)?;
            let sql = "SELECT COUNT(*) FROM key_packages WHERE device_id = ?1 \
                       AND last_resort = 0 AND claimed_at IS NULL AND published_at > ?2";
            let device_id = device_id.to_string();
            let waiting: i64 =
                tx.query_row(sql, params![device_id, stale_at(now)], |row| row.get(0))?;
            // Refused after the insert, which the failed transaction undoes:
            // only then is it known how many of these were new.
            if waiting > MAX_WAITING {
                return Err(StoreError::Conflict);
            }
            Ok(u32::try_from(waiting).unwrap_or(u32::MAX))
        })
        .await
    }

    async fn contact_token_put(
        &self,
        device_id: &DeviceId,
        row: ContactTokenRow,
        now: i64,
    ) -> StoreResult<()> {
        let device_id = device_id.to_string();
        self.write(move |tx| {
            require_live_device(tx, &device_id, now)?;
            insert_contact_token_tx(tx, &row).map(|_| ())
        })
        .await
    }

    async fn contact_token_get(&self, selector: String) -> StoreResult<Option<ContactTokenRow>> {
        self.read(move |conn| Ok(get_token(conn, &selector)?)).await
    }

    async fn contact_token_delete(
        &self,
        device_id: &DeviceId,
        selector: String,
        identity_key: [u8; 32],
        now: i64,
    ) -> StoreResult<()> {
        let device_id = device_id.to_string();
        self.write(move |tx| {
            require_live_device(tx, &device_id, now)?;
            super::reach::delete_contact_token_tx(tx, &identity_key, &selector)
        })
        .await
    }

    async fn contact_tokens_expire(&self, now: i64) -> StoreResult<u64> {
        self.write(move |tx| {
            let sql = "DELETE FROM contact_tokens WHERE expires_at <= ?1";
            let deleted = tx.execute(sql, [now])?;
            Ok(u64::try_from(deleted).unwrap_or(u64::MAX))
        })
        .await
    }

    async fn key_packages_expire(
        &self,
        claimed_cutoff: i64,
        stale_cutoff: i64,
    ) -> StoreResult<u64> {
        self.write(move |tx| {
            let sql = "DELETE FROM key_packages WHERE claimed_at <= ?1";
            let claimed = tx.execute(sql, [claimed_cutoff])?;
            let sql = "DELETE FROM welcome_tickets WHERE claimed_at <= ?1";
            let tickets = tx.execute(sql, [claimed_cutoff])?;
            let sql = "DELETE FROM key_packages \
                       WHERE last_resort = 0 AND claimed_at IS NULL AND published_at <= ?1";
            let stale = tx.execute(sql, [stale_cutoff])?;
            Ok(u64::try_from(claimed + tickets + stale).unwrap_or(u64::MAX))
        })
        .await
    }

    async fn key_packages_claim(
        &self,
        selector: String,
        secret_hash: [u8; 32],
        now: i64,
    ) -> StoreResult<([u8; 32], Vec<Vec<u8>>)> {
        self.write(move |tx| {
            // Read here, where no other claim, reset or registration runs.
            // Of two claims on a `once` token the second finds no row, and
            // a selector registered again since the caller proved its
            // secret has another hash.
            let token = get_token(tx, &selector)?.ok_or(StoreError::NotFound)?;
            let ended = token.expires_at.is_some_and(|end| end <= now);
            if ended || !ct_eq(&token.secret_hash, &secret_hash) {
                return Err(StoreError::NotFound);
            }
            let devices = live_devices_tx(tx, &token.identity_key, None)?;
            let claimed = claim_for_devices_tx(tx, &devices, now)?;
            // A claim that found nothing leaves the token as it was: the
            // invite is still good when the account has published keys.
            if token.once && !claimed.is_empty() {
                let sql = "DELETE FROM contact_tokens WHERE selector = ?1";
                tx.execute(sql, [&selector])?;
            }
            Ok((token.identity_key, claimed))
        })
        .await
    }

    async fn key_packages_claim_own(
        &self,
        identity_key: [u8; 32],
        except: DeviceId,
        now: i64,
    ) -> StoreResult<Vec<Vec<u8>>> {
        self.write(move |tx| {
            let mut devices = live_devices_tx(tx, &identity_key, Some(&except))?;
            devices.extend(super::agents::sponsored_agents_tx(tx, &identity_key, now)?);
            claim_for_devices_tx(tx, &devices, now)
        })
        .await
    }
}
