//! An account syncs only its own already-verified state (keys.md K6;
//! ARCHITECTURE.md D12). The cell sees encrypted own-group envelopes.

use rusqlite::Connection;

use crate::clock::unix_millis;
use crate::codec::new_id;
use crate::content::{Body, Envelope, Sync};
use crate::store::{StoreError, keylog};

pub(super) fn queue(tx: &Connection, after: usize) -> Result<(), StoreError> {
    let after = u64::try_from(after).map_err(|_| StoreError::Db)?;
    // Switching handles writes an old Free and new Take; no other type of
    // action writes more than two acts in this transaction.
    let handle_acts = keylog::act_page(tx, after, 2)?;
    if !handle_acts.is_empty() {
        crate::own::queue(
            tx,
            &Envelope::new(
                new_id(),
                unix_millis(),
                Body::Sync(Sync {
                    handle_acts,
                    ..Sync::default()
                }),
            ),
        )?;
    }
    Ok(())
}
