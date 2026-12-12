//! Call drawer presentation (envelopes.md E3; app.md F4; wireframe 2.6).

use rusqlite::Connection;

use super::{APP, Notification, NotificationKind, Renderer, chats, native_id, rows, should_notify};
use crate::store::{
    StoreError,
    calls::{self, Pending},
};

pub(crate) struct CallNotice {
    chat: String,
    id: String,
    kind: Kind,
}

enum Kind {
    Ring { video: bool, until: u64 },
    Missed { video: bool, replaces_ring: bool },
    Dismiss,
}

impl CallNotice {
    pub(crate) fn ring(row: &Pending) -> Self {
        Self {
            chat: row.chat.clone(),
            id: row.id.clone(),
            kind: Kind::Ring {
                video: row.video,
                until: row.ring_until,
            },
        }
    }

    pub(crate) fn missed(chat: &str, id: &str, video: bool, replaces_ring: bool) -> Self {
        Self {
            chat: chat.to_owned(),
            id: id.to_owned(),
            kind: Kind::Missed {
                video,
                replaces_ring,
            },
        }
    }

    pub(crate) fn dismiss(chat: String, id: String) -> Self {
        Self {
            chat,
            id,
            kind: Kind::Dismiss,
        }
    }

    pub(crate) fn clear_pending(conn: &Connection) -> Result<Vec<Self>, StoreError> {
        Ok(calls::reset(conn)?
            .into_iter()
            .map(|(chat, id)| Self::dismiss(chat, id))
            .collect())
    }

    fn dismissal(&self) -> Notification {
        Notification {
            native_id: native_id(&self.id),
            id: self.id.clone(),
            chat_id: self.chat.clone(),
            title: String::new(),
            body: String::new(),
            update_only: false,
            kind: NotificationKind::CallDismiss {
                call_id: self.id.clone(),
            },
        }
    }
}

impl Renderer {
    pub(crate) fn call(
        conn: &Connection,
        notice: &CallNotice,
        now: u64,
    ) -> Result<Option<Notification>, StoreError> {
        let (body, video, expires_at, replaces_ring) = match notice.kind {
            Kind::Ring { until, .. } if now >= until => return Ok(None),
            Kind::Ring { video, until } => (
                if video {
                    "Incoming video call"
                } else {
                    "Incoming call"
                },
                video,
                Some(until),
                false,
            ),
            Kind::Missed {
                video,
                replaces_ring,
            } => (
                if video {
                    "Missed video call"
                } else {
                    "Missed call"
                },
                video,
                None,
                replaces_ring,
            ),
            Kind::Dismiss => return Ok(Some(notice.dismissal())),
        };
        let Some(chat) = chats::by_id(conn, &notice.chat)? else {
            return Ok(replaces_ring.then(|| notice.dismissal()));
        };
        if !should_notify(conn, &chat, false)? {
            return Ok(replaces_ring.then(|| notice.dismissal()));
        }
        let settings = rows::get(conn)?;
        if expires_at.is_some() && !calls::presented(conn, &notice.chat, &notice.id, now)? {
            return Ok(None);
        }
        let renderer = Self {
            preview: settings.preview,
            agents: settings.agents,
        };
        Ok(Some(renderer.draw(
            &notice.id,
            &notice.chat,
            NotificationKind::Call {
                call_id: notice.id.clone(),
                video,
                expires_at,
            },
            || crate::chats::title(&chat).unwrap_or(APP).to_owned(),
            || body.to_owned(),
        )))
    }
}

#[cfg(test)]
#[path = "call_tests.rs"]
mod tests;
