//! The encodings every contract names: base64url without padding for keys,
//! tokens and bodies, standard base64 for HTTP structured fields, SHA-256
//! for references and hashes (contracts/*.json; docs/guidelines/keys.md K1,
//! K3).

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use rand::RngCore;
use rand::rngs::OsRng;
use sha2::{Digest, Sha256};

pub fn b64url(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Base64url without padding; anything else is `None`.
pub fn unb64url(text: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(text).ok()
}

/// Standard base64 with padding, as RFC 9421 and RFC 9530 fields use.
pub fn b64std(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// `N` bytes from the operating system's generator.
pub fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    OsRng.fill_bytes(&mut bytes);
    bytes
}

/// A new local id: 16 random bytes in base64url.
pub fn new_id() -> String {
    b64url(&random::<16>())
}
