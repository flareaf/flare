//! Serialize timeout, local hangup and access cancellation (E2/E4; F3/F4).

use super::authority::validate;
use super::log::{self, Changes};
use super::outbound::queue;
use super::state::{Call, changed};
use super::wire::Wire;
use crate::engine::Core;
use crate::notify::{Notification, Renderer};
use crate::outcome::{CallStateView as State, EndCall, EndReason, Event};
use crate::session::{Failure, Net, Session};

impl Core {
    pub(super) async fn finish_call(
        &self,
        id: &str,
        reason: EndReason,
        expected: Option<(State, &Net)>,
        notify_peer: bool,
    ) -> EndCall {
        let outcome = self
            .with_session(|session| {
                if *self.inner.lifecycle.borrow() || !session.owns_active_net(&session.net) {
                    return Ok(None);
                }
                let mut book = self.inner.calls.0.lock().map_err(|_| Failure::State)?;
                let Some(call) = book.calls.get_mut(id).filter(|call| {
                    call.live()
                        && call.own_net(&session.net)
                        && expected
                            .is_none_or(|(state, net)| call.state == state && call.own_net(net))
                }) else {
                    return Ok(None);
                };
                if expected.is_none()
                    && reason == EndReason::Declined
                    && call.state != State::RingingIn
                {
                    return Ok(None);
                }
                let now = self.call_now();
                if self.calls_disabled() || validate(session, &call.chat, call.peer).is_err() {
                    let changes = cancel(session, id, call, now);
                    return Ok(Some((false, self.queue_call_changes(session, changes))));
                }
                let terminal = notify_peer.then(|| call.hangup(id, reason)).flatten();
                let queued = terminal.is_some();
                let changes = close_live(session, id, call, reason, terminal, now)?;
                Ok(Some((queued, self.queue_call_changes(session, changes))))
            })
            .await;
        if let Ok(Some((queued, changes))) = outcome {
            if queued {
                self.inner.wake.notify_one();
            }
            self.publish_call_changes(changes);
            EndCall::Ended
        } else {
            EndCall::Gone
        }
    }

    pub(crate) fn recheck_call(&self, session: &mut Session) -> Result<Changes, Failure> {
        let mut book = self.inner.calls.0.lock().map_err(|_| Failure::State)?;
        let Some((id, call)) = book.active() else {
            return Ok(Changes::default());
        };
        if !session.owns_active_net(&session.net) || !call.own_net(&session.net) {
            // The current store cannot record a disposition for another writer.
            call.end(EndReason::Failed, None);
            return Ok(Changes {
                events: vec![changed(id)],
                ..Changes::default()
            });
        }
        if !self.calls_disabled() && validate(session, &call.chat, call.peer).is_ok() {
            return Ok(Changes::default());
        }
        Ok(cancel(session, id, call, self.call_now()))
    }

    pub(crate) fn suspend_call(&self, session: &mut Session) -> Changes {
        let Ok(mut book) = self.inner.calls.0.lock() else {
            return Changes::default();
        };
        book.busy.clear();
        let Some((id, call)) = book.active() else {
            return Changes::default();
        };
        if call.state == State::RingingIn
            || !call.own_net(&session.net)
            || !session.owns_active_net(&session.net)
        {
            // Closing the writer is not a disposition. The offer and its exact
            // posted-like slot survive, but neither timer nor capture does.
            let id = id.clone();
            book.calls.remove(&id);
            return Changes {
                events: vec![changed(&id)],
                ..Changes::default()
            };
        }
        cancel(session, id, call, self.call_now())
    }

    pub(crate) fn project_call_changes(
        &self,
        session: &Session,
        changes: Changes,
    ) -> (Vec<Event>, Vec<Notification>) {
        let notifications = self.project_call_notices(session, changes.notices);
        (changes.events, notifications)
    }

    pub(crate) fn project_call_notices(
        &self,
        session: &Session,
        notices: Vec<crate::notify::CallNotice>,
    ) -> Vec<Notification> {
        if notices.is_empty() {
            return Vec::new();
        }
        let now = self.call_now();
        notices
            .into_iter()
            .filter_map(|notice| {
                Renderer::call(session.store.conn(), &notice, now)
                    .ok()
                    .flatten()
            })
            .collect()
    }

    pub(crate) fn queue_call_changes(&self, session: &Session, changes: Changes) -> Vec<Event> {
        let (events, notices) = self.project_call_changes(session, changes);
        self.queue_call_notifications(session, notices);
        events
    }

    pub(crate) fn publish_call_changes(&self, events: Vec<Event>) {
        self.deliver_call_notifications();
        for event in events {
            self.emit(event);
        }
    }
}

fn cancel(session: &mut Session, id: &str, call: &mut Call, now: u64) -> Changes {
    let result = if call.state == State::RingingIn {
        let me = session.identity;
        let result = session.save(|tx| log::record(tx, (&call.chat, id), None, now, now, &me));
        call.end(EndReason::Failed, None);
        result.map(|mut changes| {
            changes.events.push(changed(id));
            changes
        })
    } else {
        close_live(session, id, call, EndReason::Failed, None, now)
    };
    result.unwrap_or_else(|_| {
        // Even a failing store must not leave RTC alive after losing authority.
        call.end(EndReason::Failed, None);
        Changes {
            events: vec![changed(id)],
            ..Changes::default()
        }
    })
}

fn close_live(
    session: &mut Session,
    id: &str,
    call: &mut Call,
    reason: EndReason,
    terminal: Option<Wire>,
    now: u64,
) -> Result<Changes, Failure> {
    let me = session.identity;
    let line = if call.state == State::RingingOut && !call.published() {
        None // No offer was queued, so nobody else saw an attempt.
    } else {
        log::line_for(call, reason, true, now)
    };
    let mut changes = session.save(|tx| {
        if let Some(terminal) = &terminal {
            queue(tx, &call.chat, terminal, now)?;
        }
        log::record(tx, (&call.chat, id), line, now, now, &me)
    })?;
    call.end(reason, terminal);
    changes.events.push(changed(id));
    Ok(changes)
}
