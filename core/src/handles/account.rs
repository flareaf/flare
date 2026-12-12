//! Whether an identity key is an account the key log holds (docs/guidelines/
//! keys.md K5, K6; docs/guidelines/envelopes.md E8; ARCHITECTURE.md D11):
//! the proof checked against this device's own checkpoint, as a handle's
//! binding is. It proves the log holds the key, never who owns it, and a
//! bare absence proves nothing either way.

use super::log;
use crate::Core;
use crate::clock::unix_seconds;
use crate::session::{Failure, Net};

/// `true` once the log's proof for `identity_key` checks; `false` when the
/// settled log has no such account (yet: a new one settles in seconds).
pub(crate) async fn verified(
    core: &Core,
    net: &Net,
    identity_key: [u8; 32],
) -> Result<bool, Failure> {
    let anchor = log::current(core, net).await?;
    let proof = match net
        .client
        .key_log_account(&identity_key, anchor.kept.size)
        .await
    {
        Err(error) if error.status() == Some(404) => return Ok(false),
        answer => answer?,
    };
    log::trust(&anchor)?
        .verify_account(&proof, identity_key, &anchor.kept.head, unix_seconds())
        .ok_or(Failure::Unverified)?;
    if proof.head.size > anchor.kept.size {
        // The proof binds a leaf under a later head: this device's own
        // checkpoint must reach exactly that head before it counts.
        let checked = log::advance(core, net, Some(&proof.head)).await?;
        if checked.kept.size != proof.head.size {
            return Err(Failure::Unverified);
        }
    }
    Ok(true)
}
