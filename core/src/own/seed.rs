//! Share a bounded page of state after actual MLS admission (D5, D12;
//! delivery.md D2 and envelopes.md E2). The durable cursor is independent
//! of the mailbox turn and rewinds for a newly accepted own Add.

use rusqlite::{Connection, OptionalExtension, params};

use crate::clock::{unix_millis, unix_seconds};
use crate::codec::new_id;
use crate::content::{Body, Envelope, Sync};
use crate::engine::Core;
use crate::session::Failure;
use crate::store::{StoreError, contacts::shared, outbox, settings};

// Bound encoded payload size as well as work: a setting is at most 1 KiB
// plus its proof, and a contact carries one ordinary reach token.
const PAGE: usize = 8;

pub(crate) fn seed_state(conn: &Connection, id: &str) -> Result<(), StoreError> {
    // The link offer can predate a rename. Forward the stored version, never
    // stamp the snapshot as a new edit that could overwrite a joining device.
    crate::profile::seed(conn, id)?;
    conn.execute(
        "INSERT INTO own_seed(chat_id, contacts, after, handles_after) VALUES (?1, 0, '', 0)
         ON CONFLICT (chat_id) DO UPDATE SET contacts = 0, after = '', handles_after = 0",
        [id],
    )?;
    Ok(())
}

impl Core {
    /// `None`: no message was queued. `Some`: queued one bounded page and
    /// whether another is due. The send turn yields between pages.
    pub(crate) async fn pump_own_seed(&self) -> Result<Option<bool>, Failure> {
        self.with_session(|session| {
            let cursor = session.store.conn().prepare_cached(
                "SELECT s.chat_id, s.contacts, s.after, s.handles_after FROM own_seed s JOIN chats c ON c.id = s.chat_id
                 WHERE c.kind = 'own' AND c.state = 'active' AND c.can_post = 1
                   AND NOT EXISTS (SELECT 1 FROM outbox o WHERE o.chat_id = c.id
                                   AND o.kind = 'message' AND o.failed = 0)",
            ).and_then(|mut stmt| stmt.query_row([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?, row.get::<_, String>(2)?, crate::store::read_uint(row, 3)?))
            }).optional()).map_err(StoreError::from)?;
            let Some((id, contacts, after, handles_after)) = cursor else { return Ok(None); };
            session.save(|tx| page(tx, &id, contacts, &after, handles_after))
        }).await
    }
}

fn page(
    conn: &Connection,
    id: &str,
    contacts: bool,
    after: &str,
    handles_after: u64,
) -> Result<Option<bool>, StoreError> {
    let mut sync = Sync {
        baseline: true,
        ..Sync::default()
    };
    sync.handle_acts = crate::store::keylog::act_page(conn, handles_after, PAGE as u32)?;
    if let Some(last) = sync.handle_acts.last() {
        conn.execute(
            "UPDATE own_seed SET handles_after = ?2 WHERE chat_id = ?1",
            params![id, crate::store::sql_uint(last.seq)?],
        )?;
        send(conn, id, sync)?;
        return Ok(Some(true));
    }
    if !contacts {
        let settings = settings::page(conn, after, PAGE + 1)?;
        let more = settings.len() > PAGE;
        sync.settings.extend(settings.into_iter().take(PAGE));
        if more {
            let last = sync.settings.last_key_value().ok_or(StoreError::Db)?.0;
            advance(conn, id, false, last)?;
        } else {
            advance(conn, id, true, "")?;
        }
        if !sync.settings.is_empty() {
            send(conn, id, sync)?;
            return Ok(Some(true));
        }
    }
    let mut rows = shared::page(conn, if contacts { after } else { "" }, PAGE + 1)?;
    let more = rows.len() > PAGE;
    if more {
        rows.truncate(PAGE);
        advance(conn, id, true, &rows.last().ok_or(StoreError::Db)?.0)?;
    } else {
        conn.execute("DELETE FROM own_seed WHERE chat_id = ?1", [id])?;
    }
    for (_, contact, block) in rows {
        if let Some(identity) = super::state::key32(&contact.identity_key)
            && let Some(frame) = crate::store::contacts::handles::projection(conn, identity)?
        {
            sync.handle_proofs.push(frame);
        }
        sync.contacts.push(contact);
        if block.blocked {
            sync.blocks.push(block);
        }
    }
    if !sync.contacts.is_empty() {
        send(conn, id, sync)?;
        return Ok(Some(more));
    }
    Ok(None)
}

fn advance(conn: &Connection, id: &str, contacts: bool, after: &str) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE own_seed SET contacts = ?2, after = ?3 WHERE chat_id = ?1",
        params![id, contacts, after],
    )?;
    Ok(())
}

fn send(conn: &Connection, id: &str, delta: Sync) -> Result<(), StoreError> {
    let bytes = Envelope::new(new_id(), unix_millis(), Body::Sync(delta))
        .to_bytes()
        .map_err(|_| StoreError::Db)?;
    outbox::queue_message(conn, id, None, &bytes, unix_seconds())
}
