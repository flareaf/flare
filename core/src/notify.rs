//! On-device lock-screen presentation (ARCHITECTURE.md §5, §7;
//! docs/guidelines/envelopes.md E3; text.md T3; wireframes 1.8, 7.5).

mod actions;
mod call;
mod call_queue;
mod needs_you;

pub(crate) use call::CallNotice;
pub(crate) use call_queue::CallQueue;

pub use crate::sync::drain_once::drain_headless;
pub(crate) use actions::{HeldButton, actions_allowed};

use rusqlite::{Connection, Transaction};
use serde::{Deserialize, Serialize};

use crate::Core;
use crate::messages::notify::{should_alert, should_notify};
use crate::outcome::{ChatKind, Event, Message, MessageState};
use crate::store::{StoreError, chats, notify as rows};

const APP: &str = "Flare";
const GENERIC: &str = "New message";
const PREVIEW_LIMIT: usize = 180;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Preview {
    NameAndMessage,
    NameOnly,
    NewMessage,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Notification {
    pub id: String,
    pub native_id: i32,
    pub chat_id: String,
    pub title: String,
    pub body: String,
    /// Update a matching native entry without posting another alert.
    #[serde(skip_serializing_if = "is_false")]
    pub update_only: bool,
    #[serde(flatten)]
    pub kind: NotificationKind,
}

fn is_false(flag: &bool) -> bool {
    !flag
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum NotificationKind {
    Message,
    Ask {
        ask_id: String,
        options: Vec<String>,
    },
    HeldSend {
        send_id: String,
        actions: bool,
    },
    /// An agent's engagement request: Review opens the confirm screen.
    Engagement {
        request_id: String,
    },
    Call {
        call_id: String,
        video: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        expires_at: Option<u64>,
    },
    CallDismiss {
        call_id: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Drained {
    Ok {
        notifications: Vec<Notification>,
        unread: u32,
        complete: bool,
    },
    Busy,
    Locked,
    NoAccount,
    Failed,
}

pub type Notifier = Box<dyn Fn(Notification) + Send + Sync>;
pub(crate) type SharedNotifier = std::sync::Arc<dyn Fn(Notification) + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum NotificationSettings {
    Ok {
        preview: Preview,
        agents: bool,
        asked: bool,
    },
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SetNotificationSettings {
    Ok,
    Failed,
}

impl Core {
    pub async fn notification_settings(&self) -> NotificationSettings {
        self.with_session(|session| {
            let settings = rows::get(session.store.conn())?;
            Ok(NotificationSettings::Ok {
                preview: settings.preview,
                agents: settings.agents,
                asked: settings.asked,
            })
        })
        .await
        .unwrap_or(NotificationSettings::Failed)
    }

    pub async fn set_notification_settings(
        &self,
        preview: Preview,
        agents: bool,
    ) -> SetNotificationSettings {
        match self
            .with_session(|session| {
                rows::set_preview_agents(session.store.conn(), preview, agents)?;
                Ok(())
            })
            .await
        {
            Ok(()) => SetNotificationSettings::Ok,
            Err(_) => SetNotificationSettings::Failed,
        }
    }

    pub async fn set_notifications_asked(&self) -> SetNotificationSettings {
        match self
            .with_session(|session| {
                rows::set_asked(session.store.conn())?;
                Ok(())
            })
            .await
        {
            Ok(()) => SetNotificationSettings::Ok,
            Err(_) => SetNotificationSettings::Failed,
        }
    }

    pub fn set_notifier(&self, notifier: Notifier) {
        if let Ok(mut slot) = self.inner.notifier.lock() {
            *slot = Some(notifier.into());
        }
    }

    pub(crate) fn notify_native(&self, notification: Notification) {
        let callback = self
            .inner
            .notifier
            .lock()
            .ok()
            .and_then(|slot| slot.clone());
        if let Some(callback) = callback {
            callback(notification);
        }
    }
}

/// One stable, non-negative i32 for every native drawer.
pub fn native_id(id: &str) -> i32 {
    let hash = id.as_bytes().iter().fold(0x811c_9dc5_u32, |hash, byte| {
        (hash ^ u32::from(*byte)).wrapping_mul(0x0100_0193)
    });
    (hash & 0x7fff_ffff) as i32
}

/// Capture under the session lock immediately before applying one mailbox item.
/// Comparing to insertion order, not the sender's clock or a cached projection,
/// works on both sides of a foreground/drain handoff and ignores edits.
pub(crate) struct Before {
    messages: i64,
    holds: i64,
    requests: i64,
}

impl Before {
    pub(crate) fn read(conn: &Connection) -> Result<Self, StoreError> {
        let (messages, holds) = rows::arrival_bounds(conn)?;
        let requests = crate::store::engagements::arrival_bound(conn)?;
        Ok(Self {
            messages,
            holds,
            requests,
        })
    }
}

pub(crate) struct Renderer {
    preview: Preview,
    agents: bool,
}

impl Renderer {
    /// Run one local transaction after the mailbox item has committed, still
    /// under the same session lock. Return presentation only after *this*
    /// transaction commits; no callback is invoked by the renderer.
    pub(crate) fn after_store(
        tx: &Transaction<'_>,
        before: Before,
        events: &[Event],
        me: &[u8; 32],
        edited_message: bool,
    ) -> Result<Vec<Notification>, StoreError> {
        let needs_changed = events.contains(&Event::NeedsYouChanged);
        // UC7: who took an engagement's seat, once their name is known.
        let joined = if events
            .iter()
            .any(|event| matches!(event, Event::MembersChanged { .. }))
        {
            crate::engagement::join_notices(tx)?
        } else {
            Vec::new()
        };
        if joined.is_empty() && !needs_changed && !events.iter().any(|event| matches!(event, Event::MessagesChanged { messages, .. } if !messages.is_empty())) {
            return Ok(Vec::new());
        }
        let settings = rows::get(tx)?;
        let renderer = Self {
            preview: settings.preview,
            agents: settings.agents,
        };
        let cutoff = before.messages.max(settings.notified_order);
        // One clock reading decides every mute in this item; an update to an
        // alert already shown is silent, so a mute never leaves stale text.
        let now = (!edited_message).then(crate::clock::unix_millis);
        let mut high = cutoff;
        let mut notifications = Vec::new();
        for notice in joined {
            if should_notify(tx, &notice.chat, false)? {
                notifications.push(renderer.joined(notice));
            }
        }
        for event in events {
            let Event::MessagesChanged { chat_id, messages } = event else {
                continue;
            };
            let mut candidates = messages
                .iter()
                .filter(|message| edited_message || message.order > cutoff)
                .peekable();
            if candidates.peek().is_none() {
                continue;
            }
            let Some(chat) = chats::by_id(tx, chat_id)? else {
                continue;
            };
            for message in candidates {
                high = high.max(message.order);
                if let Some(mut notification) = renderer.message(tx, &chat, message, now)? {
                    notification.update_only = edited_message;
                    notifications.push(notification);
                }
            }
        }
        if needs_changed {
            // Filter by arrival before the cover's limit and before decoding
            // any old preview. A full cover must not mask a new item.
            let after = (cutoff, before.holds, before.requests);
            for item in crate::agents::activity::items(tx, me, after)? {
                let chat_id = item.chat_id();
                let Some(chat) = chats::by_id(tx, chat_id)? else {
                    continue;
                };
                if should_notify(tx, &chat, false)?
                    && let Some(notification) = renderer.needs_you(item)
                {
                    notifications.push(notification);
                }
            }
        }
        if high > cutoff {
            rows::set_notified(tx, high)?;
        }
        Ok(notifications)
    }

    /// A timed mute quiets only new message alerts; storing, unread counts,
    /// receipts and wakes stay exactly as without it.
    fn message(
        &self,
        conn: &Connection,
        chat: &chats::Chat,
        message: &Message,
        now: Option<u64>,
    ) -> Result<Option<Notification>, StoreError> {
        // An ask has a timeline line too, but the Needs You projection owns it.
        if message.mine
            || message.state != MessageState::Received
            || message.system.is_some()
            || message.ask.is_some()
            || message.retracted
            || !should_alert(conn, chat, message.mentions_me, now)?
        {
            return Ok(None);
        }
        Ok(Some(self.draw(
            &message.id,
            &chat.id,
            NotificationKind::Message,
            || crate::chats::title(chat).unwrap_or(APP).to_owned(),
            || {
                let sender = message
                    .sender
                    .as_ref()
                    .and_then(|sender| sender.name.as_deref());
                if let (ChatKind::Group, Some(name)) = (chat.kind, sender) {
                    clipped([name, ": ", &message.text])
                } else {
                    clipped([message.text.as_str()])
                }
            },
        )))
    }

    fn draw(
        &self,
        id: &str,
        chat_id: &str,
        kind: NotificationKind,
        title: impl FnOnce() -> String,
        body: impl FnOnce() -> String,
    ) -> Notification {
        let (title, body) = match self.preview {
            Preview::NameAndMessage => (title(), body()),
            Preview::NameOnly => (title(), GENERIC.to_owned()),
            Preview::NewMessage => (APP.to_owned(), GENERIC.to_owned()),
        };
        Notification {
            id: id.to_owned(),
            native_id: native_id(id),
            chat_id: chat_id.to_owned(),
            title,
            body,
            update_only: false,
            kind,
        }
    }
}

fn clipped<const N: usize>(parts: [&str; N]) -> String {
    let mut result = String::new();
    let mut chars = parts.into_iter().flat_map(str::chars);
    result.extend(chars.by_ref().take(PREVIEW_LIMIT));
    if chars.next().is_some() {
        result.pop();
        result.push('…');
    }
    result
}

#[cfg(test)]
mod tests;
