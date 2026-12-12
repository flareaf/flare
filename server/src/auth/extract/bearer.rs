//! Bearer tokens of the form `selector@host/secret` (docs/guidelines/keys.md
//! K3, K4, K13; docs/guidelines/cells.md C1, C2): a contact token and an
//! engagement's. The secret is hashed before anything is looked up, and
//! compared with what was stored in constant time, against zeros when
//! nothing was, so how long a refusal takes says nothing about the
//! selector. Each scheme's extractor does its own lookup between the two.

use axum::http::{HeaderMap, header};

use crate::address::Address;
use crate::auth::tokens::{ct_eq, sha256};
use crate::state::AppState;

/// The text after `Bearer ` in the request's one `Authorization` header.
pub(crate) fn bearer(headers: &HeaderMap) -> Option<&str> {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let value = values.next().filter(|_| values.next().is_none())?;
    let (scheme, text) = value.to_str().ok()?.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then_some(text)
}

/// A token presented to the cell that holds it: its selector, and the
/// SHA-256 of its secret's text exactly as it stands in the header.
pub(crate) struct Presented {
    pub selector: String,
    pub secret_hash: [u8; 32],
}

/// The request's `selector@host/secret`, when the host is this cell.
pub(crate) fn presented(app: &AppState, headers: &HeaderMap) -> Option<Presented> {
    let (address, secret) = bearer(headers)?.split_once('/')?;
    let address: Address = address.parse().ok()?;
    if !address.is_local(&app.config) {
        return None;
    }
    Some(Presented {
        selector: address.local().to_owned(),
        secret_hash: sha256(secret.as_bytes()),
    })
}

/// Whether `secret_hash` is the hash stored for a token that counts: in
/// constant time, and as long when there is none (K4).
pub(crate) fn proves(secret_hash: &[u8; 32], stored: Option<&[u8; 32]>) -> bool {
    let matches = ct_eq(secret_hash, stored.unwrap_or(&[0u8; 32]));
    matches && stored.is_some()
}
