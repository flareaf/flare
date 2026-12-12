//! Queue one commit now when nothing is ahead of it in the chat, or keep
//! its intent behind the one waiting (docs/guidelines/delivery.md D9, D15).

use super::{CommitIntent, build};
use crate::clock::unix_seconds;
use crate::engine::Core;
use crate::outcome::UpdateKeys;
use crate::session::{Failure, Session};
use crate::store::{chats, outbox};

pub(crate) fn queue(
    session: &mut Session,
    chat: &chats::Chat,
    intent: &CommitIntent,
) -> Result<(), Failure> {
    let build_intent = intent.build_for(chat).ok_or(Failure::State)?;
    let now = unix_seconds();
    if outbox::commit_waiting(session.store.conn(), &chat.id)? {
        return session.save(|tx| outbox::queue_intent(tx, &chat.id, intent, now));
    }
    let mut group = session
        .mls
        .load_group(&chat.mls_group_id)?
        .ok_or(Failure::Mls)?;
    if let Some(built) = build(session, &mut group, build_intent)? {
        session.save(|tx| outbox::queue_commit(tx, &chat.id, &built, intent, now))?;
    } else {
        session.discard();
    }
    Ok(())
}

impl Core {
    /// Queues a fresh leaf encryption key for this device in a chat.
    pub async fn update_keys(&self, chat_id: &str) -> UpdateKeys {
        let queued = self
            .with_session(|session| {
                let Some(chat) = chats::by_id(session.store.conn(), chat_id)? else {
                    return Ok(false);
                };
                if chat.group_id.is_none() || chat.state != chats::ChatState::Active {
                    return Ok(false);
                }
                queue(session, &chat, &CommitIntent::Update)?;
                Ok(true)
            })
            .await;
        match queued {
            Ok(true) => {
                let _ = self.flush().await;
                self.inner.wake.notify_one();
                UpdateKeys::Queued
            }
            Ok(false) => UpdateKeys::NotFound,
            Err(_) => UpdateKeys::Failed,
        }
    }
}
