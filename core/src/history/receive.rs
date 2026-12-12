//! History pointers are admitted inside the own group's ordered mailbox;
//! the authorized application data is merged later (D12, E2, D13).

use rusqlite::Connection;

use crate::clock::unix_millis;
use crate::codec::new_id;
use crate::content::{Body, Envelope};
use crate::session::Net;
use crate::store::{
    StoreError,
    account::Account,
    history::{incoming, outgoing, rows},
};

use super::{
    account_data,
    archive::Archive,
    pointer::{HistoryPointer, HistoryReceipt},
};

/// Open the sealed key only after this leaf proves the sender eligible.
/// An accepted pointer and its positive receipt survive the same mailbox ACK.
pub(crate) fn accept(
    conn: &Connection,
    sender: &[u8; 32],
    net: &Net,
    pointer: &HistoryPointer,
) -> Result<bool, StoreError> {
    if !incoming::accepts(conn, sender, &pointer.blob.blob_id)?
        || net.open_history(pointer).is_none()
    {
        return Ok(false);
    }
    let packet = serde_json::to_vec(pointer).map_err(|_| StoreError::Db)?;
    incoming::accept(conn, &pointer.blob.blob_id, &packet)?;
    queue_receipt(conn, &pointer.blob.blob_id, false)?;
    Ok(true)
}

pub(crate) fn receipt(
    conn: &Connection,
    subject: &[u8; 32],
    value: HistoryReceipt,
) -> Result<bool, StoreError> {
    if crate::link::address_host(&value.blob_id).is_none() {
        return Ok(false);
    }
    if value.expired {
        outgoing::expired(conn, subject, &value.blob_id)
    } else {
        outgoing::received(conn, subject, &value.blob_id)
    }
}

pub(super) fn queue_receipt(
    conn: &Connection,
    blob_id: &str,
    expired: bool,
) -> Result<(), StoreError> {
    crate::own::queue(
        conn,
        &Envelope::new(
            new_id(),
            unix_millis(),
            Body::HistoryReceipt(HistoryReceipt {
                blob_id: blob_id.to_owned(),
                expired,
            }),
        ),
    )?;
    Ok(())
}

pub(super) fn import(
    conn: &Connection,
    account: &Account,
    identity: &[u8; 32],
    mut archive: Archive,
) -> Result<account_data::Restored, StoreError> {
    let now = unix_millis();
    let restored = account_data::restore(conn, account, identity, &mut archive, now)?;
    rows::restore_chats(conn, archive.chats, now)?;
    Ok(restored)
}

/// Invoked only as part of saving an authenticated ordinary Welcome.
pub(crate) fn merge_pending(
    conn: &Connection,
    group: &str,
    chat: &str,
) -> Result<bool, StoreError> {
    let Some(mut rows) = incoming::take_chat(conn, group)? else {
        return Ok(false);
    };
    incoming::discard_expired(conn, std::slice::from_mut(&mut rows), unix_millis())?;
    rows::merge_chat(conn, chat, &rows)?;
    Ok(true)
}
