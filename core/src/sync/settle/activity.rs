//! Application settlement projects the accepted message and the exact
//! queued Ask answer, whose card repaints when its choice or whether its
//! tally may be minimized changed (delivery.md D17; envelopes.md E2;
//! app.md F3; roadmap tasks 10, 26).

use rusqlite::Connection;

use crate::content::Envelope;
use crate::outcome::Event;
use crate::session::{Failure, Session};
use crate::store::messages::{self, State, Stored};
use crate::store::outbox::{Entry, Kind};
use crate::store::{StoreError, asks, chats, members::Names};

pub(super) type Update = (Option<Stored>, bool);

pub(super) fn settle(
    tx: &Connection,
    entry: &Entry,
    me: &[u8; 32],
    state: State,
) -> Result<Update, StoreError> {
    if let Some(id) = &entry.message_id {
        messages::set_state(tx, &entry.chat_id, id, state)?;
        let stored = messages::get(tx, &entry.chat_id, id)?;
        if state == State::Sent && stored.as_ref().is_some_and(|row| row.has_attachments) {
            crate::store::attachments::incoming::adopt_sent(tx, &entry.chat_id, id)?;
        }
        return Ok((stored, false));
    }
    if entry.kind == Kind::Message
        && let Some(envelope) = entry
            .plaintext
            .as_deref()
            .and_then(|bytes| Envelope::from_bytes(bytes).ok())
        && let Some((ask, needs_changed)) =
            asks::settle_answer(tx, &entry.chat_id, me, &envelope, state == State::Sent)?
    {
        return Ok((messages::get(tx, &entry.chat_id, &ask)?, needs_changed));
    }
    Ok((None, false))
}

pub(super) fn events(
    session: &Session,
    chat_id: String,
    (stored, needs_changed): Update,
) -> Result<Vec<Event>, Failure> {
    let conn = session.store.conn();
    let me = &session.me();
    let mut events =
        Vec::with_capacity(1 + usize::from(stored.is_some()) + usize::from(needs_changed));
    if let Some(stored) = stored {
        let names = Names::new();
        let message = if stored.message.system.is_none()
            && let Some(chat) = chats::by_id(conn, &chat_id)?
        {
            let names = if stored.message.sender.is_some() || stored.message.reply_to.is_some() {
                crate::chats::names(conn, &chat)?
            } else {
                names
            };
            crate::chats::message_for(conn, &chat, &stored, &names, me)?
        } else {
            crate::chats::message(&stored, &names, me)
        };
        events.push(Event::MessagesChanged {
            chat_id,
            messages: vec![message],
        });
    }
    if needs_changed {
        events.push(Event::NeedsYouChanged);
    }
    events.push(Event::ChatsChanged);
    Ok(events)
}
