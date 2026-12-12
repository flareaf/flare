//! The sealed bundle a link's key opens: the lander, the room's GroupInfo
//! and its ratchet tree, always inline (docs/guidelines/envelopes.md E9;
//! contracts/engagement.json `bundle`). The cell stores it and never reads it.

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use serde::{Deserialize, Serialize};

use crate::codec::{b64url, random, unb64url};

const AAD_PREFIX: &[u8] = b"flare engagement bundle v1\0";
const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;
/// `nonce ‖ ciphertext ‖ tag` is at most this many bytes.
pub const MAX_SEALED: usize = 262_144;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bundle {
    /// The lander's wire (E8).
    pub lander: Vec<u8>,
    /// The room's MLS GroupInfo message.
    pub group_info: Vec<u8>,
    /// The room's ratchet tree.
    pub tree: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BundleError {
    /// Too large to seal, or not the size of a sealed bundle.
    Length,
    /// Not sealed under this key for this selector.
    Refused,
    /// Opened, but not the bundle's JSON.
    Format,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Plain {
    lander: String,
    group_info: String,
    tree: String,
}

/// Seals under `key` with a fresh random nonce, bound to `selector`.
pub fn seal(key: &[u8; 32], selector: &str, bundle: &Bundle) -> Result<Vec<u8>, BundleError> {
    let plain = serde_json::to_vec(&Plain {
        lander: b64url(&bundle.lander),
        group_info: b64url(&bundle.group_info),
        tree: b64url(&bundle.tree),
    })
    .map_err(|_| BundleError::Format)?;
    if NONCE_LEN + plain.len() + TAG_LEN > MAX_SEALED {
        return Err(BundleError::Length);
    }
    let nonce = random::<NONCE_LEN>();
    let sealed = Aes256Gcm::new(key.into())
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: &plain,
                aad: &aad(selector),
            },
        )
        .map_err(|_| BundleError::Refused)?;
    let mut out = Vec::with_capacity(NONCE_LEN + sealed.len());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&sealed);
    Ok(out)
}

/// Opens what the cell served for `selector`. The lander inside is still
/// unchecked: verify it before showing anything.
pub fn open(key: &[u8; 32], selector: &str, bytes: &[u8]) -> Result<Bundle, BundleError> {
    if !(NONCE_LEN + TAG_LEN..=MAX_SEALED).contains(&bytes.len()) {
        return Err(BundleError::Length);
    }
    let (nonce, sealed) = bytes.split_at(NONCE_LEN);
    let plain = Aes256Gcm::new(key.into())
        .decrypt(
            Nonce::from_slice(nonce),
            Payload {
                msg: sealed,
                aad: &aad(selector),
            },
        )
        .map_err(|_| BundleError::Refused)?;
    let plain: Plain = serde_json::from_slice(&plain).map_err(|_| BundleError::Format)?;
    let field = |text: &str| unb64url(text).ok_or(BundleError::Format);
    Ok(Bundle {
        lander: field(&plain.lander)?,
        group_info: field(&plain.group_info)?,
        tree: field(&plain.tree)?,
    })
}

fn aad(selector: &str) -> Vec<u8> {
    let mut aad = Vec::with_capacity(AAD_PREFIX.len() + selector.len());
    aad.extend_from_slice(AAD_PREFIX);
    aad.extend_from_slice(selector.as_bytes());
    aad
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_sealed_bundle_opens_only_under_its_key_and_selector() {
        let key = [7; 32];
        let bundle = Bundle {
            lander: vec![1, 2, 3],
            group_info: vec![4; 40],
            tree: vec![5; 300],
        };
        let sealed = seal(&key, "sel", &bundle).unwrap();
        assert_ne!(sealed, seal(&key, "sel", &bundle).unwrap(), "fresh nonce");
        assert_eq!(open(&key, "sel", &sealed), Ok(bundle.clone()));
        assert_eq!(open(&key, "sel2", &sealed), Err(BundleError::Refused));
        assert_eq!(open(&[8; 32], "sel", &sealed), Err(BundleError::Refused));
        let too_big = Bundle {
            tree: vec![0; MAX_SEALED],
            ..bundle
        };
        assert_eq!(seal(&key, "sel", &too_big), Err(BundleError::Length));
    }
}
