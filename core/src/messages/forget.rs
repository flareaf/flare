//! Local and authenticated own-device deletion (ARCHITECTURE.md D5;
//! docs/guidelines/envelopes.md E2, E3; wireframe 2.5).

use rusqlite::Connection;

use crate::Core;
use crate::clock::{unix_millis, unix_seconds};
use crate::codec::new_id;
use crate::content::{Body, Envelope};
use crate::history::valid_message_id;
use crate::outcome::{DeleteForMe, Event};
use crate::session::Failure;
use crate::store::{StoreError, forgotten, search};

// Keep the own-group frame bounded even if a long selection spans pages.
const MAX_TARGETS: usize = 200;

impl Core {
    pub async fn delete_for_me(&self, chat_id: &str, ids: &[String]) -> DeleteForMe {
        if ids.is_empty() || !ids.iter().all(|id| valid_message_id(id)) {
            return DeleteForMe::NotFound;
        }
        let saved = self
            .with_session(|session| {
                if session.agent.is_some() {
                    return Err(Failure::Policy);
                }
                let deleted = session.save(|tx| {
                    let at = unix_seconds();
                    let mut deleted = Vec::new();
                    for targets in ids.chunks(MAX_TARGETS) {
                        let forgotten = forgotten::forget(tx, chat_id, targets, at)?;
                        if !forgotten.is_empty() {
                            let envelope = Envelope::new(
                                new_id(),
                                unix_millis(),
                                Body::DeleteForMe {
                                    targets: forgotten.clone(),
                                },
                            );
                            crate::own::queue(tx, &envelope)?;
                            deleted.extend(forgotten);
                        }
                    }
                    Ok(deleted)
                })?;
                if !deleted.is_empty() {
                    let _ = search::optimize(session.store.conn());
                }
                Ok(deleted)
            })
            .await;
        match saved {
            Ok(deleted) if !deleted.is_empty() => {
                let count = deleted.len() as u32;
                self.inner.wake.notify_one();
                self.emit(Event::MessagesRemoved {
                    chat_id: chat_id.to_owned(),
                    message_ids: deleted,
                });
                self.emit(Event::ChatsChanged);
                DeleteForMe::Deleted { count }
            }
            Ok(_) => DeleteForMe::NotFound,
            Err(_) => DeleteForMe::Failed,
        }
    }
}

pub(crate) fn forget_here(
    tx: &Connection,
    targets: &[String],
    at: u64,
) -> Result<Vec<Event>, StoreError> {
    if targets.len() > MAX_TARGETS || !targets.iter().all(|id| valid_message_id(id)) {
        return Ok(Vec::new());
    }
    let deleted = forgotten::forget_anywhere(tx, targets, at)?;
    if deleted.is_empty() {
        return Ok(Vec::new());
    }
    let mut events = Vec::with_capacity(deleted.len() + 1);
    events.extend(
        deleted
            .into_iter()
            .map(|(chat_id, message_ids)| Event::MessagesRemoved {
                chat_id,
                message_ids,
            }),
    );
    events.push(Event::ChatsChanged);
    Ok(events)
}
