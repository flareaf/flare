//! Order native call draws without invoking a host under the profile writer
//! (app.md F3/F4; docs/guidelines/envelopes.md E3).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Weak};

use super::{Notification, NotificationKind};
use crate::engine::Core;
use crate::session::{Net, Session};
use crate::store::calls;

#[derive(Default)]
pub(crate) struct CallQueue(Mutex<Queue>);

#[derive(Default)]
struct Queue {
    pending: VecDeque<Entry>,
    running: bool,
}

struct Entry {
    notification: Notification,
    net: Weak<Net>,
}

impl Core {
    /// Called while applying a disposition on the exact profile writer. A
    /// terminal disposition supersedes a ring that has not been dispatched.
    pub(crate) fn queue_call_notifications(&self, session: &Session, notices: Vec<Notification>) {
        if notices.is_empty() {
            return;
        }
        let Ok(mut queue) = self.inner.call_queue.0.lock() else {
            return;
        };
        let net = Arc::downgrade(&session.net);
        for notification in notices {
            if !is_ring(&notification) {
                queue.pending.retain(|old| {
                    !is_ring(&old.notification)
                        || old.notification.id != notification.id
                        || old.notification.chat_id != notification.chat_id
                        || !Weak::ptr_eq(&old.net, &net)
                });
            }
            queue.pending.push_back(Entry {
                notification,
                net: net.clone(),
            });
        }
    }

    /// Called after releasing the session guard. A native callback may block
    /// on its UI thread or reenter core, so this worker is not awaited.
    pub(crate) fn deliver_call_notifications(&self) {
        let start = self.inner.call_queue.0.lock().is_ok_and(|mut queue| {
            if queue.running || queue.pending.is_empty() {
                return false;
            }
            queue.running = true;
            true
        });
        if !start {
            return;
        }
        let owner = Arc::downgrade(&self.inner);
        tokio::task::spawn_blocking(move || {
            while let Some(inner) = owner.upgrade() {
                let core = Core { inner };
                let next = core.inner.call_queue.0.lock().ok().and_then(|mut queue| {
                    let next = queue.pending.pop_front();
                    if next.is_none() {
                        queue.running = false;
                    }
                    next
                });
                let Some(next) = next else {
                    return;
                };
                if core.call_notification_current(&next) {
                    core.notify_native(next.notification);
                }
            }
        });
    }

    fn call_notification_current(&self, entry: &Entry) -> bool {
        match &entry.notification.kind {
            // A dismissal is bound to the posted slot, not current access to
            // the account. Revocation and erase explicitly need to send it.
            NotificationKind::CallDismiss { .. } => true,
            NotificationKind::Call { expires_at, .. } => {
                let Some(net) = entry.net.upgrade() else {
                    return false;
                };
                let session = self.inner.session.blocking_lock();
                let Some(session) = session
                    .as_ref()
                    .filter(|session| session.owns_active_net(&net))
                else {
                    return false;
                };
                expires_at.is_none_or(|expires| {
                    let now = self.call_now();
                    now < expires
                        && calls::is_ringing(
                            session.store.conn(),
                            &entry.notification.chat_id,
                            &entry.notification.id,
                            now,
                        )
                        .unwrap_or(false)
                })
            }
            _ => false,
        }
    }
}

fn is_ring(entry: &Notification) -> bool {
    matches!(
        entry.kind,
        NotificationKind::Call {
            expires_at: Some(_),
            ..
        }
    )
}
