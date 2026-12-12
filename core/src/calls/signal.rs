//! Route private call signals after authenticating the exact leaf and chat.
//! Mailbox cursor and any control response commit before in-memory state
//! changes (envelopes.md E1/E2/E4; delivery.md D2; app.md F2/F4).

use std::sync::Arc;

use openmls::prelude::MlsGroup;

use super::authority::Direct;
use super::log;
use super::outbound::{from_body, queue};
use super::pending::{self, as_call};
use super::state::{Book, Call, Refusal, changed};
use super::timers::RING_IN_MS;
use super::wire::{FRESH_MS, Subject, Wire, fresh, offer_video, pending_end};
use crate::content::{CallStep, Envelope};
use crate::credential::Kind;
use crate::engine::Core;
use crate::notify::CallNotice;
use crate::outcome::{CallDirection, CallStateView, EndReason, Event};
use crate::receive::Effects;
use crate::session::{Failure, Session};
use crate::store::{account, calls, chats::Chat, messages::System};

pub(crate) struct Incoming {
    pub sender: Subject,
    pub subject: Subject,
    pub kind: Kind,
    pub seq: u64,
    pub envelope: Envelope,
}

struct Routed<'a> {
    direct: Direct<'a>,
    chat: &'a Chat,
    subject: Subject,
    sibling: bool,
    wire: Wire,
    seq: u64,
    at: u64,
    now: u64,
}

impl Core {
    pub(crate) fn receive_call(
        &self,
        session: &mut Session,
        chat: &Chat,
        group: &MlsGroup,
        incoming: Incoming,
        effects: &mut Effects,
    ) -> Result<Vec<Event>, Failure> {
        let Incoming {
            sender,
            subject,
            kind,
            seq,
            envelope,
        } = incoming;
        let at = envelope.sent_at;
        let now = self.call_now();
        let Some(wire) = from_body(envelope.body) else {
            return pass(session, seq);
        };
        if !wire.valid() || at > now.saturating_add(FRESH_MS) {
            return pass(session, seq);
        }
        let Ok(direct) = Direct::inspect(session, chat, group) else {
            return pass(session, seq);
        };
        let Some(sibling) = direct.current_sender(sender, subject, kind) else {
            return pass(session, seq);
        };
        if subject == direct.own()
            || wire.selection() && !wire.target.is_some_and(|key| direct.admits_own(key))
        {
            return pass(session, seq);
        }
        let route = Routed {
            direct,
            chat,
            subject,
            sibling,
            wire,
            seq,
            at,
            now,
        };
        let mut book = self.inner.calls.0.lock().map_err(|_| Failure::State)?;
        book.prune();
        let foreground_writer = effects.live_calls && !*self.inner.lifecycle.borrow();
        if foreground_writer && let Some(call) = book.calls.get_mut(&route.wire.id) {
            if !call.own_net(&session.net)
                || call.chat != chat.id
                || !fresh(now, at)
                || call
                    .peer
                    .is_some_and(|peer| !route.direct.admits_peer(peer))
            {
                return pass(session, seq);
            }
            return self.receive_live(session, call, route, effects);
        }
        if let Some(row) = calls::get(session.store.conn(), &chat.id, &route.wire.id)? {
            return receive_pending(session, row, route, effects);
        }
        if sibling
            || route.wire.step != CallStep::Offer
            || route.wire.id != route.wire.round
            || calls::closed(session.store.conn(), &chat.id, &route.wire.id, now)?
            || self.calls_disabled()
        {
            return pass(session, seq);
        }
        self.receive_offer(session, &mut book, route, effects, foreground_writer)
    }

    fn receive_live(
        &self,
        session: &mut Session,
        call: &mut Call,
        route: Routed<'_>,
        effects: &mut Effects,
    ) -> Result<Vec<Event>, Failure> {
        let Routed {
            direct,
            subject,
            sibling,
            wire,
            seq,
            now,
            ..
        } = route;
        let own = direct.own();
        if let Some(reason) = call.remote_end(sibling, own, subject, &wire) {
            let me = session.identity;
            let line = log::line_for(call, reason, sibling, now);
            let mut closed = session.save(|tx| {
                account::set_since(tx, seq)?;
                log::record(tx, (&call.chat, &wire.id), line, now, now, &me)
            })?;
            call.end(reason, None);
            effects.calls.extend(closed.notices);
            closed.events.push(changed(&wire.id));
            return Ok(closed.events);
        }
        if call.live() && call.state != CallStateView::Active && now >= call.deadline {
            return pass(session, seq);
        }
        let selection =
            (!sibling && wire.target == Some(own) && call.selects(&wire)).then(|| Wire {
                id: wire.id.clone(),
                round: wire.round.clone(),
                target: Some(subject),
                step: CallStep::Candidate,
                payload: None,
            });
        session.save(|tx| {
            account::set_since(tx, seq)?;
            if let Some(selection) = &selection {
                queue(tx, &call.chat, selection, now)?;
            }
            Ok(())
        })?;
        effects.queued |= selection.is_some();
        let previous = call.state;
        // Arms Connecting only when the authenticated first answer actually won.
        let id = wire.id.clone();
        if !call.remote(sibling, own, subject, wire) {
            return Ok(Vec::new());
        }
        if previous != call.state {
            self.arm_call(&id, call, now);
        }
        Ok(vec![Event::CallChanged { call_id: id }])
    }

    fn receive_offer(
        &self,
        session: &mut Session,
        book: &mut Book,
        route: Routed<'_>,
        effects: &mut Effects,
        live: bool,
    ) -> Result<Vec<Event>, Failure> {
        let Routed {
            chat,
            mut wire,
            seq,
            subject,
            at,
            now,
            ..
        } = route;
        let Some(offer) = wire.payload.take() else {
            return pass(session, seq);
        };
        let row = calls::Pending {
            chat: chat.id.clone(),
            id: wire.id,
            subject,
            video: offer_video(&offer),
            offer,
            sent_at: at,
            ring_until: at.min(now).saturating_add(RING_IN_MS),
        };
        let rings = row.ring_until > now;
        let me = session.identity;
        let mut dropped = None;
        let mut events = Vec::new();
        if live
            && rings
            && let Some((id, current)) = book.active()
        {
            if current.chat == chat.id
                && current.own_net(&session.net)
                && current.direction == CallDirection::Out
                && current.state == CallStateView::RingingOut
            {
                // Crossed dials converge on the published smaller id.
                if current.published() && *id < row.id {
                    return pass(session, seq);
                }
                dropped = Some((id.clone(), current.published()));
            } else {
                return refuse(session, book, row, seq, now, effects);
            }
        }
        if rings && calls::has_fresh(session.store.conn(), now)? {
            return if live {
                refuse(session, book, row, seq, now, effects)
            } else {
                pass(session, seq)
            };
        }
        let glare = session.save(|tx| {
            account::set_since(tx, seq)?;
            calls::insert(tx, &row)?;
            dropped
                .as_ref()
                .filter(|(_, published)| *published)
                .map(|(id, _)| {
                    log::record(tx, (&chat.id, id), Some(System::CallFailed), now, now, &me)
                })
                .transpose()
        })?;
        if let Some(closed) = glare {
            events.extend(closed.events);
        }
        if let Some((id, _)) = dropped
            && let Some(current) = book.calls.get_mut(&id)
        {
            current.end(EndReason::Busy, None);
            events.push(changed(&id));
        }
        if rings {
            events.push(changed(&row.id));
            effects.calls.push(CallNotice::ring(&row));
            if live {
                let (id, mut call) = as_call(session, row);
                self.arm_call(&id, &mut call, now);
                book.insert(id, call);
            }
        }
        Ok(events)
    }
}

fn receive_pending(
    session: &mut Session,
    row: calls::Pending,
    route: Routed<'_>,
    effects: &mut Effects,
) -> Result<Vec<Event>, Failure> {
    let Routed {
        subject,
        sibling,
        direct,
        wire,
        seq,
        now,
        at,
        ..
    } = route;
    // Historical controls can resolve their exact authenticated root offer.
    if !direct.admits_peer(row.subject) || at.saturating_add(FRESH_MS) < row.sent_at {
        return pass(session, seq);
    }
    let Some(reason) = pending_end(&wire, row.subject, direct.own(), subject, sibling) else {
        return pass(session, seq);
    };
    let me = session.identity;
    let closed = session.save(|tx| {
        account::set_since(tx, seq)?;
        pending::close(tx, &row, Some((reason, sibling)), now, &me)
    })?;
    effects.calls.extend(closed.notices);
    Ok(closed.events)
}

fn refuse(
    session: &mut Session,
    book: &mut Book,
    row: calls::Pending,
    seq: u64,
    now: u64,
    effects: &mut Effects,
) -> Result<Vec<Event>, Failure> {
    let refusal = Wire {
        round: row.id.clone(),
        id: row.id,
        target: Some(row.subject),
        step: CallStep::Hangup,
        payload: Some("busy".to_owned()),
    };
    let me = session.identity;
    let closed = session.save(|tx| {
        account::set_since(tx, seq)?;
        queue(tx, &row.chat, &refusal, now)?;
        log::record(
            tx,
            (&row.chat, &refusal.id),
            Some(System::CallFailed),
            now,
            now,
            &me,
        )
    })?;
    effects.queued = true;
    book.refuse(Refusal {
        chat: row.chat,
        wire: refusal,
        net: Arc::downgrade(&session.net),
    });
    Ok(closed.events)
}

fn pass(session: &mut Session, seq: u64) -> Result<Vec<Event>, Failure> {
    session.save(|tx| account::set_since(tx, seq))?;
    Ok(Vec::new())
}
