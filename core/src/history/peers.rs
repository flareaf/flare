//! Old devices can stand down on an ordered sibling offer, even when the
//! recipient is asleep. Only its receipt records acceptance (D12 and E1).

use std::collections::HashMap;
use std::sync::Arc;

use openmls::prelude::MlsGroup;
use rusqlite::{Connection, params};

use crate::device_book::registered_devices;
use crate::engine::Core;
use crate::outcome::Event;
use crate::session::{Failure, Net};
use crate::store::{StoreError, history::outgoing};

use super::pointer::HistoryPointer;

/// A key first seen on an older group epoch can witness a later admission.
/// Leaves already present in the validated snapshot predate this Add.
pub(super) fn record_members(
    conn: &Connection,
    group: &MlsGroup,
    adds: &[[u8; 32]],
) -> Result<(), StoreError> {
    let epoch = group.epoch().as_u64() as i64;
    let mut stmt = conn.prepare_cached(
        "INSERT INTO history_members (leaf_key, first_epoch) VALUES (?1, ?2) ON CONFLICT(leaf_key) DO NOTHING",
    )?;
    for member in group.members() {
        let key: [u8; 32] = member
            .signature_key
            .try_into()
            .map_err(|_| StoreError::Db)?;
        let first = if adds.contains(&key) {
            epoch
        } else {
            epoch.saturating_sub(1)
        };
        stmt.execute(params![key, first])?;
    }
    Ok(())
}

/// Save candidate metadata with the ordered mailbox cursor. The cell's
/// verified roster binds its addressed id to a subject before it can settle.
pub(crate) fn observe(
    conn: &Connection,
    net: &Net,
    sender: &[u8; 32],
    pointer: &HistoryPointer,
) -> Result<bool, StoreError> {
    if !pointer.valid_descriptor()
        || net.device_id().as_deref() == Some(pointer.device.as_str())
        || crate::link::address_host(&pointer.device) != Some(net.client.cell().host.as_str())
    {
        return Ok(false);
    }
    // Bound this queue even if a buggy device sends offers for unknown ids.
    // A full queue doesn't affect the intended recipient or its receipt.
    Ok(conn.execute(
        "INSERT INTO history_peer_offers (device_id, sender, blob_id)
         SELECT ?1, ?2, ?3 WHERE EXISTS (
             SELECT 1 FROM history_out h JOIN history_members m ON m.leaf_key = ?2
             WHERE m.first_epoch < h.admitted_epoch AND h.phase IN ('pending', 'queued', 'failed')
         ) AND (SELECT count(*) FROM history_peer_offers) < 1000
         ON CONFLICT(device_id, sender) DO NOTHING",
        params![pointer.device, sender, pointer.blob.blob_id],
    )? != 0)
}

pub(super) fn waiting(conn: &Connection) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM history_peer_offers)",
        [],
        |row| row.get(0),
    )?)
}

pub(super) fn reconcile<'a>(
    conn: &Connection,
    roster: impl IntoIterator<Item = (&'a str, &'a [u8; 32])>,
) -> Result<bool, StoreError> {
    if !waiting(conn)? {
        return Ok(false);
    }
    let targets: HashMap<_, _> = roster.into_iter().collect();
    let offers = {
        let mut stmt = conn.prepare_cached(
            "SELECT device_id, sender, blob_id FROM history_peer_offers ORDER BY seq",
        )?;
        stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, [u8; 32]>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?
    };
    let mut changed = false;
    for (device, sender, blob) in offers {
        if let Some(target) = targets.get(device.as_str()) {
            changed |= outgoing::observed(conn, target, &sender, &blob)?;
        }
    }
    conn.execute("DELETE FROM history_peer_offers", [])?;
    Ok(changed)
}

impl Core {
    pub(super) async fn reconcile_history_offers(&self) -> Result<bool, Failure> {
        let Some((net, identity)) = self
            .with_session(|session| {
                Ok(waiting(session.store.conn())?
                    .then(|| (Arc::clone(&session.net), session.identity)))
            })
            .await?
        else {
            return Ok(false);
        };
        let roster = registered_devices(&net, &identity).await?;
        let changed = self
            .with_session(|session| {
                if !session.owns_active_net(&net) {
                    return Ok(false);
                }
                session.save(|tx| {
                    reconcile(
                        tx,
                        roster
                            .iter()
                            .map(|device| (device.device_id.as_str(), &device.subject_key)),
                    )
                })
            })
            .await?;
        if changed {
            self.emit(Event::DevicesChanged)
        }
        Ok(changed)
    }
}
