//! One receiver for followed and finite mailboxes (docs/guidelines/delivery.md
//! D2, D6; docs/guidelines/envelopes.md E3; docs/app-push.md).

use reqwest::Method;
use serde_json::json;

use super::stage;
use crate::engine::Core;
use crate::net::Body;
use crate::net::mailbox::{Item, Kind, Line};
use crate::notify::{Before, Notification, NotificationKind, Renderer};
use crate::outcome::Event;
use crate::receive::{self, Applied, Effects};
use crate::session::{Failure, Net, Session};
use crate::store::{account, account::MailboxCursor};

pub(super) enum Delivery<'a> {
    Native,
    Collect(&'a mut Vec<Notification>),
}

impl Delivery<'_> {
    fn calls(&mut self, core: &Core, session: &Session, notifications: Vec<Notification>) {
        match self {
            Self::Native => core.queue_call_notifications(session, notifications),
            Self::Collect(collected) => {
                for next in notifications {
                    let ring = collected.iter().position(|entry| {
                        entry.id == next.id
                            && entry.chat_id == next.chat_id
                            && matches!(
                                entry.kind,
                                NotificationKind::Call {
                                    expires_at: Some(_),
                                    ..
                                }
                            )
                    });
                    if let Some(index) = ring {
                        collected.remove(index);
                        if matches!(next.kind, NotificationKind::CallDismiss { .. }) {
                            // This exact ring has never left this finite reader.
                            continue;
                        }
                    }
                    collected.push(next);
                }
            }
        }
    }
}

pub(super) enum Step {
    Continue { queued: bool },
    End { complete: bool },
}

impl Core {
    // The followed caller holds the outbox turn while applying/acking a line;
    // the catch-up caller already holds it. Taking it here would deadlock.
    pub(super) async fn take_line(
        &self,
        net: &Net,
        cursor: &mut MailboxCursor,
        line: Line,
        output: &mut Delivery<'_>,
    ) -> Result<Step, Failure> {
        let queued = match line {
            Line::End | Line::Ping => {
                let current = self.settle_calls_at_idle(net, *cursor, output).await?;
                if matches!(line, Line::End) || !current {
                    return Ok(Step::End { complete: current });
                }
                false
            }
            Line::Reset => {
                let Some((current, events)) = self
                    .with_session(|session| {
                        if !session.owns_active_net(net) {
                            return Ok(None);
                        }
                        let Some((cursor, mut changes)) = receive::reset_current(session, *cursor)?
                        else {
                            return Ok(None);
                        };
                        changes.events.extend(self.invalidate_call());
                        let (events, notices) = self.project_call_changes(session, changes);
                        output.calls(self, session, notices);
                        Ok(Some((cursor, events)))
                    })
                    .await?
                else {
                    return Ok(Step::End { complete: false });
                };
                *cursor = current;
                self.deliver_call_notifications();
                for event in events {
                    self.emit(event);
                }
                false
            }
            Line::Item(item) => {
                let Some(queued) = self.take_item(net, cursor, &item, output).await? else {
                    return Ok(Step::End { complete: false });
                };
                queued
            }
        };
        Ok(Step::Continue { queued })
    }

    async fn settle_calls_at_idle(
        &self,
        net: &Net,
        cursor: MailboxCursor,
        output: &mut Delivery<'_>,
    ) -> Result<bool, Failure> {
        let activate = matches!(output, Delivery::Native);
        loop {
            let Some((events, more)) = self
                .with_session(|session| {
                    if !session.owns_active_net(net)
                        || account::mailbox_cursor(session.store.conn())?.generation
                            != cursor.generation
                    {
                        return Ok(None);
                    }
                    let (changes, more) = self.settle_pending(session, activate)?;
                    let (events, notices) = self.project_call_changes(session, changes);
                    output.calls(self, session, notices);
                    Ok(Some((events, more)))
                })
                .await?
            else {
                return Ok(false);
            };
            self.deliver_call_notifications();
            for event in events {
                self.emit(event);
            }
            if !more {
                return Ok(true);
            }
            tokio::task::yield_now().await;
        }
    }

    async fn take_item(
        &self,
        net: &Net,
        cursor: &mut MailboxCursor,
        item: &Item,
        output: &mut Delivery<'_>,
    ) -> Result<Option<bool>, Failure> {
        let tree = if item.kind == Kind::Welcome {
            self.tree_for_welcome(net, *cursor, item).await?
        } else {
            None
        };
        let calls = Some((self, matches!(output, Delivery::Native)));
        let draw = match output {
            Delivery::Native => self.inner.notifier.lock().is_ok_and(|slot| slot.is_some()),
            Delivery::Collect(_) => true,
        };
        let (applied, notifications) = self
            .with_session(|session| {
                if !session.owns_active_net(net) {
                    return Ok((Applied::Obsolete, None));
                }
                // Presentation is secondary to delivery. In particular a
                // local settings/read error must not block ACKing a replay.
                let before = draw.then(|| Before::read(session.store.conn()));
                let mut applied = stage(session, |session| {
                    receive::apply(
                        session,
                        *cursor,
                        item,
                        tree.as_deref().map(Vec::as_slice),
                        calls,
                    )
                })?;
                if let Applied::New(events, effects) = &mut applied {
                    if matches!(item.kind, Kind::Commit | Kind::Welcome) {
                        let changes = self.recheck_call_authority(session)?;
                        events.extend(changes.events);
                        effects.calls.extend(changes.notices);
                    }
                    if draw && !effects.calls.is_empty() {
                        let notices =
                            self.project_call_notices(session, std::mem::take(&mut effects.calls));
                        output.calls(self, session, notices);
                    }
                }
                let notifications = match (&applied, before) {
                    (Applied::New(events, effects), Some(before)) if !events.is_empty() => {
                        let me = session.me();
                        Some(before.and_then(|before| {
                            session.store.tx(|tx| {
                                Renderer::after_store(
                                    tx,
                                    before,
                                    events,
                                    &me,
                                    effects.edited_message,
                                )
                            })
                        }))
                    }
                    _ => None,
                };
                Ok((applied, notifications))
            })
            .await?;
        self.deliver_call_notifications();
        let queued = match applied {
            Applied::Obsolete => return Ok(None),
            Applied::Replay => false,
            Applied::New(events, effects) => self.mail_applied(net, item.kind, events, effects),
        };
        let presented = notifications.map_or(Ok(()), |notifications| {
            notifications.map(|notifications| match output {
                Delivery::Native => {
                    for notification in notifications {
                        self.notify_native(notification);
                    }
                }
                Delivery::Collect(collected) => collected.extend(notifications),
            })
        });
        cursor.since = Some(item.seq);
        // Re-ack replays in the exact generation, but never a buffered item
        // from a stream invalidated by another stream's reset.
        let ack = json!({ "through_seq": item.seq });
        net.signed(
            Method::POST,
            "/v1/mailbox/acks",
            Some(Body::json(&ack)?),
            &[],
        )
        .await?;
        presented?;
        Ok(Some(queued))
    }

    fn mail_applied(&self, net: &Net, kind: Kind, events: Vec<Event>, effects: Effects) -> bool {
        if effects.upgrade {
            self.inner.legacy_wake.notify_one();
        }
        if effects.reach_dirty {
            self.inner.reach_wake.notify_one();
        }
        if effects.approval_ready {
            self.inner.approving.wake.notify_one();
        }
        if effects.history {
            self.inner.history_wake.notify_one();
        }
        if effects.agent_activity {
            self.inner.agents_wake.notify_one();
        }
        if effects.host_refill {
            self.inner.keys_wake.notify_one();
        }
        if kind == Kind::Welcome {
            self.inner.own_wake.notify_one();
            self.inner.keys_wake.notify_one();
        }
        if matches!(kind, Kind::Commit | Kind::Welcome) {
            self.inner.maintenance_wake.notify_one();
            self.inner.history_wake.notify_one();
        }
        self.wake_host_after_mail(net, effects.host_files || kind != Kind::Message);
        if kind == Kind::Welcome && !events.is_empty() {
            // A drain can be settling a send under the outbox turn.
            // Schedule registration without doing it on that path.
            self.wake_own_admission_for_chat();
            self.inner.reach_wake.notify_one();
            self.inner.legacy_wake.notify_one();
        }
        for event in events {
            if event == Event::DevicesChanged {
                self.inner.own_wake.notify_one();
                self.inner.maintenance_wake.notify_one();
                self.inner.history_wake.notify_one();
            }
            if event == Event::AgentsChanged {
                self.wake_agents();
            }
            self.emit(event);
        }
        effects.queued || kind != Kind::Message
    }
}
