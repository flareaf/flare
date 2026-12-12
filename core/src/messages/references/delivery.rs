//! A pin's way to the cell (docs/guidelines/delivery.md D15–D17;
//! docs/guidelines/envelopes.md E1): checked before sealing and right before
//! every post, stamped by this session's knowledge of the cell's time, and
//! settled by the cell's answer, its own echo or a definite refusal.

use rusqlite::Connection;

use super::{corrected, in_bound, may_pin, next_stamp, pinnable};
use crate::clock::unix_millis;
use crate::content::{Body, Envelope};
use crate::outcome::Event;
use crate::session::{Failure, Session};
use crate::store::chats::{self, Chat};
use crate::store::outbox::{self, Entry, Kind};
use crate::store::{StoreError, references};

/// Whether an outbox entry may be sealed now.
pub(crate) enum Seal {
    /// Seal it with the bytes it holds.
    Go,
    /// Not until this session has heard the cell's time.
    Wait,
    /// This person may no longer pin it here, or its target is gone.
    Refuse,
}

/// What to do with the bytes a post holds, decided right before it goes.
pub(crate) enum Handoff {
    /// Post them. For a pin, whether an earlier attempt may be at the cell.
    Post { was_exposed: Option<bool> },
    /// Do not post them; these events say what changed.
    Skip(Vec<Event>),
}

/// A queued pin's envelope; anything else is `None`.
fn pin_of(entry: &Entry) -> Option<Envelope> {
    if entry.kind != Kind::Message || entry.message_id.is_some() {
        return None;
    }
    Envelope::from_bytes(entry.plaintext.as_deref()?)
        .ok()
        .filter(|envelope| matches!(envelope.body, Body::Pin { .. }))
}

/// A pin may go to the cell only while this person may pin here and its
/// target is still there.
fn eligible(session: &Session, chat: &Chat, envelope: &Envelope) -> Result<bool, Failure> {
    let Body::Pin { target, .. } = &envelope.body else {
        return Ok(true);
    };
    Ok(session.agent.is_none()
        && may_pin(chat)
        && pinnable(session.store.conn(), &chat.id, target, unix_millis())?.is_some())
}

/// Before an entry is sealed. A sealed pin keeps its bytes: one that may be
/// at the cell is only replayed, any other must still be eligible. An
/// unsealed one is sealed only once this session knows the cell's time, and
/// if its queued stamp would be refused by that clock it is restamped, still
/// after every action it follows.
pub(crate) fn before_seal(
    session: &mut Session,
    chat: &Chat,
    entry: &mut Entry,
) -> Result<Seal, Failure> {
    let Some(envelope) = pin_of(entry) else {
        return Ok(Seal::Go);
    };
    if entry.body.is_some() && references::exposed(session.store.conn(), entry.seq)? {
        return Ok(Seal::Go);
    }
    if !eligible(session, chat, &envelope)? {
        return Ok(Seal::Refuse);
    }
    if entry.body.is_some() {
        return Ok(Seal::Go);
    }
    // One read: the cell's time known together with its offset.
    let Some(offset) = session.net.client.cell_offset() else {
        return Ok(Seal::Wait);
    };
    let now = corrected(unix_millis(), offset);
    if in_bound(envelope.sent_at, now) {
        return Ok(Seal::Go);
    }
    let at = next_stamp(references::before(session.store.conn(), entry.seq)?, now);
    if !in_bound(at, now) {
        return Ok(Seal::Refuse);
    }
    let bytes = Envelope {
        sent_at: at,
        ..envelope
    }
    .to_bytes()
    .map_err(|_| Failure::State)?;
    session.save(|tx| references::rebase(tx, entry.seq, &bytes, at))?;
    entry.plaintext = Some(bytes);
    Ok(Seal::Go)
}

/// Right before an entry is posted, every time, under the session lock. An
/// entry gone or resealed since it was prepared is not posted with the bytes
/// held for it. A pin no longer eligible is not posted again (`discard`);
/// one that goes is marked as possibly at the cell first.
pub(crate) fn handoff(session: &mut Session, seq: i64, key: &str) -> Result<Handoff, Failure> {
    let conn = session.store.conn();
    let Some(entry) =
        outbox::get(conn, seq)?.filter(|entry| entry.key == key && entry.body.is_some())
    else {
        return Ok(Handoff::Skip(Vec::new()));
    };
    let Some(envelope) = pin_of(&entry) else {
        return Ok(Handoff::Post { was_exposed: None });
    };
    let chat = chats::target_by_id(conn, &entry.chat_id)?.ok_or(Failure::State)?;
    let me = session.identity;
    if !eligible(session, &chat, &envelope)? {
        let events = session.save(|tx| discard(tx, seq, &me))?;
        return Ok(Handoff::Skip(events.into_iter().collect()));
    }
    let was_exposed = session.save(|tx| references::begin(tx, seq))?;
    Ok(Handoff::Post { was_exposed })
}

/// The cell refused this entry for good, or it may not be posted: a pin
/// leaves the outbox and this device's shelf shows the accepted state
/// again. One whose attempt may already be at the cell is watched for: the
/// mailbox echo of its exact bytes still makes it accepted.
pub(crate) fn discard(
    tx: &Connection,
    seq: i64,
    me: &[u8; 32],
) -> Result<Option<Event>, StoreError> {
    if references::exposed(tx, seq)?
        && let Some(sealed) = outbox::get(tx, seq)?.and_then(|entry| entry.body)
    {
        references::watch(tx, seq, &sealed)?;
    }
    let Some(chat_id) = references::settle_send(tx, seq, me, false)? else {
        return Ok(None);
    };
    outbox::remove(tx, seq)?;
    Ok(Some(Event::ReferencesChanged { chat_id }))
}

/// The cell accepted this entry: a pin becomes an accepted action, ordered
/// by its own stamp like every other device's copy of it.
pub(crate) fn accepted(
    tx: &Connection,
    seq: i64,
    me: &[u8; 32],
) -> Result<Option<Event>, StoreError> {
    Ok(references::settle_send(tx, seq, me, true)?
        .map(|chat_id| Event::ReferencesChanged { chat_id }))
}

/// The mailbox delivered this device's own application message: the exact
/// bytes of a pin still queued or watched for settle it as accepted, so a
/// send with no definite answer is never posted again or lost.
pub(crate) fn echoed(
    tx: &Connection,
    chat_id: &str,
    sealed: &[u8],
    me: &[u8; 32],
) -> Result<Option<Event>, StoreError> {
    Ok(
        references::echoed(tx, chat_id, sealed, me)?.then(|| Event::ReferencesChanged {
            chat_id: chat_id.to_owned(),
        }),
    )
}
