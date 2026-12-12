//! Restore a pending offer only against the current MLS roster (E2/E4; D2).

use rusqlite::Connection;

use super::authority::validate;
use super::log::{self, Changes};
use super::state::{Book, Call, changed};
use super::timers::RING_IN_MS;
use super::wire::FRESH_MS;
use crate::engine::Core;
use crate::notify::CallNotice;
use crate::outcome::EndReason;
use crate::session::{Failure, Session};
use crate::store::{
    StoreError,
    calls::{self, Pending},
    messages::System,
};

pub(super) fn as_call(session: &Session, row: Pending) -> (String, Call) {
    let id = row.id;
    let mut call = Call::incoming(
        row.chat,
        &session.net,
        row.subject,
        id.clone(),
        row.offer,
        row.video,
    );
    call.deadline = row.ring_until;
    (id, call)
}

pub(super) fn close(
    tx: &Connection,
    row: &Pending,
    disposition: Option<(EndReason, bool)>,
    now: u64,
    me: &[u8; 32],
) -> Result<Changes, StoreError> {
    let line = disposition.and_then(|(reason, by_me)| {
        Some(match reason {
            EndReason::AnsweredElsewhere => return None,
            EndReason::Missed | EndReason::HungUp => System::CallMissed { video: row.video },
            EndReason::Declined => System::CallDeclined { by_me },
            EndReason::Failed | EndReason::Unreachable | EndReason::Busy => System::CallFailed,
        })
    });
    let at = if matches!(line, Some(System::CallMissed { .. })) {
        row.sent_at.min(now)
    } else {
        now
    };
    let mut changes = log::record(tx, (&row.chat, &row.id), line, now, at, me)?;
    changes.events.push(changed(&row.id));
    Ok(changes)
}

impl Core {
    pub(crate) async fn refresh_ringing(&self, exact: Option<&str>) {
        if *self.inner.lifecycle.borrow() {
            return;
        }
        let outcome = self
            .with_session(|session| {
                let mut changes = self.recheck_call(session)?;
                let mut book = self.inner.calls.0.lock().map_err(|_| Failure::State)?;
                let now = self.call_now();
                if let Some(id) = exact
                    && book.calls.get(id).is_none_or(|call| !call.live())
                {
                    // The OS presented this exact offer, but a readmission is not
                    // an idle boundary: an unread sibling answer may still win.
                    let dismissed = session.save(|tx| calls::clear_expired(tx, id, now))?;
                    changes.notices.extend(
                        dismissed
                            .into_iter()
                            .map(|(chat, id)| CallNotice::dismiss(chat, id)),
                    );
                }
                self.restore_call(session, &mut book, now, &mut changes, true)?;
                Ok(self.queue_call_changes(session, changes))
            })
            .await;
        if let Ok(changes) = outcome {
            self.publish_call_changes(changes);
        }
    }

    pub(crate) fn recheck_call_authority(&self, session: &mut Session) -> Result<Changes, Failure> {
        let mut changes = self.recheck_call(session)?;
        let mut book = self.inner.calls.0.lock().map_err(|_| Failure::State)?;
        self.restore_call(session, &mut book, self.call_now(), &mut changes, false)?;
        Ok(changes)
    }

    /// A caught-up reader can resolve expired rows after applying buffered
    /// root dispositions. A command can only restore a still-fresh offer.
    pub(crate) fn settle_pending(
        &self,
        session: &mut Session,
        activate: bool,
    ) -> Result<(Changes, bool), Failure> {
        let mut changes = self.recheck_call(session)?;
        if session.agent.is_some() || !session.owns_active_net(&session.net) {
            return Ok((changes, false));
        }
        let mut book = self.inner.calls.0.lock().map_err(|_| Failure::State)?;
        let now = self.call_now();
        let due = calls::expiring(session.store.conn(), now)?;
        let full = due.len() == calls::EXPIRY_BATCH;
        let mut progressed = false;
        for row in due {
            // A running call owns its timeout and comparison against answers.
            if book.calls.get(&row.id).is_some_and(|call| {
                call.live() && call.own_net(&session.net) && call.chat == row.chat
            }) {
                continue;
            }
            let missed = self
                .pending_authorized(session, &row, now)?
                .then_some((EndReason::Missed, false));
            let me = session.identity;
            changes.append(session.save(|tx| close(tx, &row, missed, now, &me))?);
            progressed = true;
        }
        self.restore_call(session, &mut book, now, &mut changes, activate)?;
        Ok((changes, full && progressed))
    }

    pub(super) fn restore_call(
        &self,
        session: &mut Session,
        book: &mut Book,
        now: u64,
        changes: &mut Changes,
        activate: bool,
    ) -> Result<(), Failure> {
        if session.agent.is_some() || !session.owns_active_net(&session.net) {
            return Ok(());
        }
        let Some(row) = calls::ringing(session.store.conn(), now)? else {
            return Ok(());
        };
        if !self.pending_authorized(session, &row, now)? {
            let me = session.identity;
            changes.append(session.save(|tx| close(tx, &row, None, now, &me))?);
        } else if activate && !*self.inner.lifecycle.borrow() && book.active().is_none() {
            let (id, mut call) = as_call(session, row);
            self.arm_call(&id, &mut call, now);
            changes.events.push(changed(&id));
            book.insert(id, call);
        }
        Ok(())
    }

    fn pending_authorized(
        &self,
        session: &Session,
        row: &Pending,
        now: u64,
    ) -> Result<bool, Failure> {
        if self.calls_disabled()
            || row.sent_at > now.saturating_add(FRESH_MS)
            || row.ring_until > now.saturating_add(RING_IN_MS)
        {
            return Ok(false);
        }
        match validate(session, &row.chat, Some(row.subject)) {
            Ok(()) => Ok(true),
            Err(Failure::Policy) => Ok(false),
            Err(other) => Err(other),
        }
    }
}
