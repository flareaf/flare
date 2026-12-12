//! The person's name and handle as the profile screen needs them
//! (ARCHITECTURE.md §7, D3, D5; docs/guidelines/envelopes.md E1–E3 and text.md T1).

use rusqlite::Connection;

use crate::clock::{unix_millis, unix_seconds};
use crate::codec::new_id;
use crate::content::{Body, Envelope, Profile};
use crate::engine::Core;
use crate::outcome::{Event, ProfileResult, SetProfile};
use crate::session::Failure;
use crate::store::{StoreError, account, chats, keylog, outbox};
use crate::text::clean_name;

impl Core {
    pub async fn profile(&self) -> ProfileResult {
        self.with_session(|session| {
            if session.agent.is_some() {
                return Err(Failure::Policy);
            }
            let conn = session.store.conn();
            Ok(ProfileResult::Ok {
                name: account::display_name(conn)?.name,
                handle: keylog::active_handle(conn)?,
                photo_stamp: crate::store::photos::local_stamp(conn)?,
            })
        })
        .await
        .unwrap_or(ProfileResult::Failed)
    }

    /// Write the name and its encrypted delivery work in one transaction.
    pub async fn set_profile(&self, raw: &str) -> SetProfile {
        let Some(name) = clean_name(raw) else {
            return SetProfile::InvalidName;
        };
        let saved = self
            .with_session(|session| {
                if session.agent.is_some() {
                    return Err(Failure::Policy);
                }
                session.save(|tx| rename(tx, name))
            })
            .await;
        match saved {
            Ok(true) => {
                self.inner.wake.notify_one();
                self.emit(Event::ChatsChanged);
                SetProfile::Saved
            }
            Ok(false) => SetProfile::Saved,
            Err(_) => SetProfile::Failed,
        }
    }
}

fn rename(conn: &Connection, name: String) -> Result<bool, StoreError> {
    let prior = account::display_name(conn)?;
    if prior.name == name {
        return Ok(false);
    }
    // Two edits on one device are ordered even within a millisecond, after
    // a clock correction, or after observing a newer sibling's stamp.
    let at = unix_millis().max(prior.at + 1);
    let event = new_id();
    account::set_name(conn, &name, at, &event)?;
    let bytes = encode(account::DisplayName { name, at, event })?;
    let now = unix_seconds();
    for chat in chats::active_conversations(conn)? {
        outbox::queue_message(conn, &chat, None, &bytes, now)?;
    }
    crate::own::queue_plaintext(conn, &bytes)?;
    Ok(true)
}

fn encode(current: account::DisplayName) -> Result<Vec<u8>, StoreError> {
    let versioned = current.at != 0;
    let (id, at) = if versioned {
        (current.event, current.at)
    } else {
        (new_id(), unix_millis())
    };
    Envelope::new(
        id,
        at,
        Body::Profile(Profile {
            name: current.name,
            versioned,
            photo: None,
            photo_stamp: None,
        }),
    )
    .to_bytes()
    .map_err(|_| StoreError::Db)
}

pub(crate) fn announce(conn: &Connection) -> Result<Vec<u8>, StoreError> {
    encode(account::display_name(conn)?)
}

pub(crate) fn seed(conn: &Connection, chat: &str) -> Result<(), StoreError> {
    let current = account::display_name(conn)?;
    if current.at != 0 {
        let bytes = encode(current)?;
        outbox::queue_message(conn, chat, None, &bytes, unix_seconds())?;
    }
    crate::media::photos::enqueue(conn, chat)
}
