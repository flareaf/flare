//! Minimizing a typed card's optional detail on this device only
//! (docs/guidelines/app.md F3, F6; docs/guidelines/envelopes.md E2, E3;
//! docs/guidelines/release.md R9 for a web preview). A call names the state
//! it wants, never a toggle, and is checked again in the transaction that
//! keeps it: a person's own session, the chat as listed now, the message
//! still visible, neither a notice nor deleted, at the revision the person
//! saw, and a card of that kind that may be minimized now. Nothing is
//! queued, marked read, sent or pushed: the message's change event is
//! raised here, on this device, and no one else's view changes.

use rusqlite::Connection;

use crate::clock::unix_millis;
use crate::engine::{Core, Loaded};
use crate::outcome::{CardKind, Event, Message, ServerInfo, SetCardCompact};
use crate::store::{StoreError, card_display, chats, messages};

impl Core {
    /// Minimizes (`compact`) or brings back one card's detail on this
    /// device, for the message as read at `revision`.
    pub async fn set_card_compact(
        &self,
        chat_id: &str,
        message_id: &str,
        kind: CardKind,
        revision: u64,
        compact: bool,
    ) -> SetCardCompact {
        if kind == CardKind::Web && !cfg!(feature = "private-link-previews") {
            return SetCardCompact::Unsupported;
        }
        if !crate::history::valid_message_id(message_id) {
            return SetCardCompact::NotFound;
        }
        let (mut guard, loaded) = self.session().await;
        let (Loaded::Ready, Some(session)) = (loaded, guard.as_mut()) else {
            return SetCardCompact::Failed;
        };
        if session.agent.is_some() || session.net.access_lost() {
            return SetCardCompact::Failed;
        }
        let me = session.me();
        let home = session.net.client.cell().clone();
        let wanted = Wanted {
            chat_id,
            message_id,
            kind,
            revision,
            compact,
        };
        // The session first, then the home's cached offer held unchanged
        // through the whole transaction: a withdrawal waits for it, or wins.
        let saved = self.with_home_offer(&home, |info| {
            session.save(|tx| keep(tx, &wanted, &me, info))
        });
        drop(guard);
        match saved {
            Ok(Ok(message)) => {
                // The views only: a display choice wakes no backup, mailbox,
                // media or roster work.
                self.notify_views(Event::MessagesChanged {
                    chat_id: chat_id.to_owned(),
                    messages: vec![message.clone()],
                });
                SetCardCompact::Ok { message }
            }
            Ok(Err(refused)) => refused,
            Err(_) => SetCardCompact::Failed,
        }
    }
}

struct Wanted<'a> {
    chat_id: &'a str,
    message_id: &'a str,
    kind: CardKind,
    revision: u64,
    compact: bool,
}

/// In the caller's transaction: every check, then the one keyed write and
/// the message as it now shows.
fn keep(
    tx: &Connection,
    wanted: &Wanted,
    me: &[u8; 32],
    info: &ServerInfo,
) -> Result<Result<Message, SetCardCompact>, StoreError> {
    let (chat_id, id) = (wanted.chat_id, wanted.message_id);
    let now = unix_millis();
    let Some(chat) = chats::listed_by_id(tx, chat_id, now)? else {
        return Ok(Err(SetCardCompact::NotFound));
    };
    let Some(stored) = messages::visible(tx, chat_id, id, now)? else {
        return Ok(Err(SetCardCompact::NotFound));
    };
    let row = &stored.message;
    if row.system.is_some() || row.retracted {
        return Ok(Err(SetCardCompact::Ineligible));
    }
    if card_display::revision(row.edited_at) != wanted.revision {
        return Ok(Err(SetCardCompact::Stale));
    }
    let eligible = match wanted.kind {
        CardKind::Contact => {
            stored.has_card && crate::store::cards::view(tx, chat_id, id, now)?.is_some()
        }
        CardKind::Ask => match crate::store::asks::get(tx, chat_id, id)? {
            Some(ask) => crate::agents::asks::compactable(tx, &chat, id, &ask.asker, me)?,
            None => false,
        },
        CardKind::Web => web(tx, chat_id, id, now, info)?,
    };
    if !eligible {
        return Ok(Err(SetCardCompact::Ineligible));
    }
    card_display::set(
        tx,
        chat_id,
        id,
        wanted.kind,
        wanted.revision,
        wanted.compact,
    )?;
    crate::messages::render_one(tx, &chat, me, &stored).map(Ok)
}

/// A web preview drawn on this device now: offered, the switch on, and a
/// snapshot that still holds against its text (release.md R9).
#[cfg(feature = "private-link-previews")]
fn web(
    tx: &Connection,
    chat_id: &str,
    id: &str,
    now: u64,
    info: &ServerInfo,
) -> Result<bool, StoreError> {
    crate::previews::drawn(tx, chat_id, id, now, info)
}

#[cfg(not(feature = "private-link-previews"))]
fn web(
    _tx: &Connection,
    _chat_id: &str,
    _id: &str,
    _now: u64,
    _info: &ServerInfo,
) -> Result<bool, StoreError> {
    Ok(false)
}

#[cfg(test)]
mod tests;
