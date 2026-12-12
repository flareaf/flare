//! Close the stream before suspension, reopen on return (docs/app-push.md;
//! docs/guidelines/delivery.md D2 and app.md F2).

use crate::engine::Core;
use crate::outcome::{ConnectionState, Event};

impl Core {
    /// Stop following the mailbox and release the store for a headless drain.
    pub async fn pause(&self) {
        self.inner.lifecycle.send_if_modified(|paused| {
            let changed = !*paused;
            *paused = true;
            changed
        });
        // Suspension ends every link-preview request and snapshot (R9).
        #[cfg(feature = "private-link-previews")]
        self.inner.previews.clear();
        let core = self.clone();
        // The shell bounds its wait. Keep closing even if that wait times out.
        let _ = tokio::spawn(async move {
            let changes = {
                let mut slot = core.inner.session.lock().await;
                if *core.inner.lifecycle.borrow() {
                    slot.as_mut().map(|session| {
                        let changes = core.suspend_call(session);
                        core.queue_call_changes(session, changes)
                    })
                } else {
                    None
                }
            };
            if let Some(changes) = changes {
                core.publish_call_changes(changes);
            }
            let _turn = core.inner.mailbox_turn.lock().await;
            let mut session = core.inner.session.lock().await;
            if *core.inner.lifecycle.borrow() {
                // The mailbox turn is returned only after the connected
                // future (including its response body) has been dropped.
                *session = None;
                drop(session);
                core.set_connection(ConnectionState::Offline);
            }
        })
        .await;
    }

    /// Wake reconnect and refresh views after a headless drain may have written.
    pub fn resume(&self) {
        self.inner.lifecycle.send_if_modified(|paused| {
            let changed = *paused;
            *paused = false;
            changed
        });
        self.inner.wake.notify_one();
        self.emit(Event::ChatsChanged);
        self.emit(Event::NeedsYouChanged);
    }
}
