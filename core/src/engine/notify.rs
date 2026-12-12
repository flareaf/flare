//! Core listener delivery and wake-up signals (app.md F6; delivery.md D2).

use super::Core;
use crate::outcome::{AttachmentState, ConnectionState, Event};

impl Core {
    pub(crate) fn emit(&self, event: Event) {
        match &event {
            Event::MessagesChanged { messages, .. } => {
                let mut timed = false;
                let mut retracted = false;
                let mut remote = false;
                for row in messages {
                    timed |= row.expires_at.is_some();
                    retracted |= row.retracted;
                    remote |= row
                        .attachments
                        .iter()
                        .any(|file| file.state == AttachmentState::Remote);
                }
                if timed {
                    self.inner.expiry_wake.notify_one();
                }
                if retracted {
                    self.wake_media();
                } else if remote {
                    self.inner.cache_wake.notify_one();
                }
            }
            Event::ServerInfoChanged => {
                self.wake_media();
                self.inner.wake.notify_one();
            }
            Event::Connection(_) | Event::MessagesRemoved { .. } => self.wake_media(),
            Event::ChatsChanged | Event::MembersChanged { .. } | Event::DevicesChanged => {
                self.inner.photo_wake.notify_one()
            }
            _ => {}
        }
        (self.inner.listener)(event);
    }

    /// Tell the host's views alone, waking no core work (release.md R9).
    pub(crate) fn notify_views(&self, event: Event) {
        (self.inner.listener)(event);
    }

    fn wake_media(&self) {
        self.inner.media_wake.notify_one();
        self.inner.cache_wake.notify_one();
        self.inner.photo_wake.notify_one();
        self.inner.cache_settled.notify_waiters();
    }

    pub(crate) fn set_connection(&self, state: ConnectionState) {
        let changed = match self.inner.connection.lock() {
            Ok(mut held) if *held != state => {
                *held = state;
                true
            }
            _ => false,
        };
        if changed {
            self.inner.host_settled.notify_waiters();
            self.inner.host_files_wake.notify_one();
            self.emit(Event::Connection(state));
        }
    }
}
