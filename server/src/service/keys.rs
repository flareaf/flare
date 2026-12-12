//! Key packages and contact tokens (docs/guidelines/keys.md K3, K4, K12;
//! docs/guidelines/cells.md C1; docs/guidelines/delivery.md D3;
//! ARCHITECTURE.md D4): a device publishes key packages, an account
//! registers the tokens that unlock them, and a claim takes one package per
//! device. The server names a package by the hash of its bytes and never
//! reads them.

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::address::Address;
use crate::api::delivery::contact::{NewContactToken, TokenUses};
use crate::api::delivery::keys::{ClaimedKeys, KeyPackageUpload};
use crate::auth::extract::{Claimer, Device};
use crate::auth::tokens::{b64, sha256, unb64};
use crate::error::{ApiError, ApiResult};
use crate::refusal;
use crate::state::AppState;
use crate::store::StoreError;
use crate::store::keys::{ContactTokenRow, KeyPackage, stale_at};

/// The longest selector a token may have.
const MAX_SELECTOR: usize = 64;
/// The most key packages one request may carry.
const MAX_PACKAGES: usize = 100;
/// The largest key package. An MLS KeyPackage is a few hundred bytes, or a
/// few kilobytes with a post-quantum key in it.
const MAX_PACKAGE_BYTES: usize = 16 * 1024;
/// How long the row of a claimed key package is kept: as long as the
/// server keeps undelivered ciphertext (D3). A welcome names the package
/// by this row; after it the reference is unknown.
pub const CLAIMED_KEPT_DAYS: i64 = 30;

/// Deletes the rows of key packages claimed `CLAIMED_KEPT_DAYS` ago or
/// earlier, and the ordinary packages nobody claimed in
/// `PACKAGE_FRESH_DAYS` (K12). The sweeper's `key_packages` job.
pub async fn expire(app: &AppState, now: OffsetDateTime) -> ApiResult<u64> {
    let now = now.unix_timestamp();
    let claimed = now - CLAIMED_KEPT_DAYS * 86_400;
    Ok(app
        .store
        .key_packages_expire(claimed, stale_at(now))
        .await?)
}

/// How a welcome names a key package: `base64url(SHA-256(bytes))@host`,
/// an address like every other id (C1).
pub fn key_package_ref(bytes: &[u8], host: &str) -> ApiResult<String> {
    Address::new(&b64(&sha256(bytes)), host)
        .map(|reference| reference.to_string())
        .map_err(|_| ApiError::Internal("key package ref"))
}

/// Key packages as a body carries them, each with the reference this cell
/// gives it. Every upload of key packages comes through here, so here is
/// where their number and size are bounded.
pub fn packages(app: &AppState, texts: &[String]) -> ApiResult<Vec<KeyPackage>> {
    if texts.len() > MAX_PACKAGES {
        return Err(ApiError::Unprocessable(refusal::TOO_MANY_KEY_PACKAGES));
    }
    texts.iter().map(|text| package(app, text)).collect()
}

fn package(app: &AppState, text: &str) -> ApiResult<KeyPackage> {
    let bytes = unb64(text).filter(|bytes| !bytes.is_empty());
    let bytes = bytes.ok_or(ApiError::Unprocessable(refusal::KEY_PACKAGE_INVALID))?;
    if bytes.len() > MAX_PACKAGE_BYTES {
        return Err(ApiError::TooLarge(refusal::KEY_PACKAGE_TOO_LARGE));
    }
    Ok((key_package_ref(&bytes, &app.config.cell_host)?, bytes))
}

/// Stores key packages for the caller's own device and returns how many
/// fresh ordinary ones wait. An agent publishes its own the same way.
pub async fn publish(
    app: &AppState,
    caller: &Device,
    device_id: &str,
    body: KeyPackageUpload,
) -> ApiResult<u32> {
    if device_id != caller.device_id.to_string() {
        return Err(ApiError::Forbidden(refusal::NOT_YOUR_DEVICE));
    }
    let ordinary = packages(app, &body.key_packages)?;
    let last_resort = body.last_resort.as_deref();
    let last_resort = last_resort.map(|text| package(app, text)).transpose()?;
    let device_id = caller.device_id.clone();
    let now = app.clock.unix();
    let put = app
        .store
        .key_packages_put(device_id, ordinary, last_resort, now);
    put.await.map_err(|error| match error {
        StoreError::Conflict => ApiError::Conflict(refusal::KEY_PACKAGES_WAITING),
        other => other.into(),
    })
}

/// One key package per device: of the token's account, or of the caller's
/// own account without the caller.
pub async fn claim(app: &AppState, claimer: Claimer) -> ApiResult<ClaimedKeys> {
    let now = app.clock.unix();
    let (identity_key, claimed) = match claimer {
        Claimer::Grant(grant) => {
            let claim = app
                .store
                .key_packages_claim(grant.selector, grant.secret_hash, now);
            claim.await.map_err(|error| match error {
                // Spent, reset or ended since the extractor read it.
                StoreError::NotFound => ApiError::Unauthorized(refusal::CONTACT_TOKEN),
                other => other.into(),
            })?
        }
        Claimer::Own(device) => {
            device.person()?;
            let own = app
                .store
                .key_packages_claim_own(device.identity_key, device.device_id, now);
            (device.identity_key, own.await?)
        }
    };
    Ok(ClaimedKeys {
        identity_key: b64(&identity_key),
        key_packages: claimed.iter().map(|bytes| b64(bytes)).collect(),
    })
}

/// Registers a contact token for the caller's account. The body carries the
/// hash of the secret half; the secret never reaches the server (K3).
pub async fn register(app: &AppState, caller: &Device, body: NewContactToken) -> ApiResult<()> {
    caller.person()?;
    if !is_selector(&body.selector) {
        return Err(ApiError::Unprocessable(refusal::SELECTOR));
    }
    let secret_hash = unb64(&body.secret_hash).and_then(|hash| <[u8; 32]>::try_from(hash).ok());
    let secret_hash = secret_hash.ok_or(ApiError::Unprocessable(refusal::SECRET_HASH))?;
    let expires_at = match &body.expires_at {
        None => None,
        Some(text) => {
            let stated = OffsetDateTime::parse(text, &Rfc3339).map(OffsetDateTime::unix_timestamp);
            let ends = stated.ok().filter(|ends| *ends > app.clock.unix());
            Some(ends.ok_or(ApiError::Unprocessable(refusal::EXPIRES_AT))?)
        }
    };
    let row = ContactTokenRow {
        selector: body.selector,
        secret_hash,
        identity_key: caller.identity_key,
        once: matches!(body.uses, TokenUses::Once),
        expires_at,
    };
    let put = app
        .store
        .contact_token_put(&caller.device_id, row, app.clock.unix())
        .await;
    put.map_err(|error| match error {
        StoreError::Conflict => ApiError::Conflict(refusal::SELECTOR_TAKEN),
        other => other.into(),
    })
}

/// Deletes the caller's own token with this selector. A selector the
/// account does not have is answered the same way, so the caller learns
/// nothing about another account's tokens.
pub async fn reset(app: &AppState, caller: &Device, selector: &str) -> ApiResult<()> {
    caller.person()?;
    let delete = app.store.contact_token_delete(
        &caller.device_id,
        selector.to_owned(),
        caller.identity_key,
        app.clock.unix(),
    );
    Ok(delete.await?)
}

/// 1 to 64 of `A-Z a-z 0-9 _ -`: what fits before the `@` of a token and
/// in a path.
pub(crate) fn is_selector(text: &str) -> bool {
    let allowed = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    (1..=MAX_SELECTOR).contains(&text.len()) && text.bytes().all(allowed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reference_is_the_hash_of_the_bytes_at_the_host() {
        let reference = key_package_ref(b"abc", "cell.test");
        let expected = "ungWv48Bz-pBQUDeXa4iI7ADYaOWF3qctBD_YfIAFa0@cell.test";
        assert_eq!(reference.as_deref(), Ok(expected));
        assert!(key_package_ref(b"abc", "Not A Host").is_err());
    }

    #[test]
    fn a_selector_is_short_and_plain() {
        assert!(is_selector("Ab0_-"));
        assert!(is_selector(&"a".repeat(64)));
        let long = "a".repeat(65);
        for bad in ["", "has space", "a@b", "a/b", "é", long.as_str()] {
            assert!(!is_selector(bad), "{bad}");
        }
    }
}
