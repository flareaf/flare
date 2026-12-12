//! The bearer shapes a cell checks without reading MLS: contact tokens, key
//! package references and delivery-token hashes (contracts/contact_token.json,
//! key_package_ref.json, delivery_token.json; docs/guidelines/keys.md K3,
//! K11; docs/guidelines/delivery.md D9, D16).

use crate::codec::{b64url, new_id, random, sha256};

/// `<selector>@<host>/<secret>`, spent as `Authorization: Bearer`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContactToken {
    pub selector: String,
    pub host: String,
    pub secret: String,
}

impl ContactToken {
    /// A new token for the cell `host`: a random selector and 32 random
    /// bytes of secret, both base64url.
    pub fn generate(host: &str) -> ContactToken {
        ContactToken {
            selector: new_id(),
            host: host.to_owned(),
            secret: b64url(&random::<32>()),
        }
    }

    /// Reads a token: the selector is 1 to 64 of `A-Z a-z 0-9 _ -`, the host
    /// is everything between `@` and the first `/`, the secret the rest.
    pub fn parse(text: &str) -> Option<ContactToken> {
        let (selector, rest) = text.split_once('@')?;
        let (host, secret) = rest.split_once('/')?;
        let selector_ok = (1..=64).contains(&selector.len())
            && selector
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
        if !selector_ok || host.is_empty() || secret.is_empty() {
            return None;
        }
        let host_ok = host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b':'));
        if !host_ok || secret.chars().any(char::is_whitespace) {
            return None;
        }
        Some(ContactToken {
            selector: selector.to_owned(),
            host: host.to_owned(),
            secret: secret.to_owned(),
        })
    }

    /// The token as it travels.
    pub fn text(&self) -> String {
        format!("{}@{}/{}", self.selector, self.host, self.secret)
    }

    /// What the cell is given at registration: SHA-256 of the secret's bytes
    /// exactly as they stand in the token.
    pub fn secret_hash(&self) -> String {
        b64url(&sha256(self.secret.as_bytes()))
    }
}

/// How a welcome names the key package it was made for.
pub fn key_package_ref(key_package: &[u8], host: &str) -> String {
    format!("{}@{host}", b64url(&sha256(key_package)))
}

/// The hash a cell keeps of a group's delivery token: SHA-256 of the 32
/// bytes, not of their base64url text.
pub fn delivery_token_hash(token: &[u8]) -> String {
    b64url(&sha256(token))
}
