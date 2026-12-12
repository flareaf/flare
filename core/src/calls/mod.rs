//! Call signaling uses private MLS application messages; WebRTC, not core,
//! owns DTLS/media keys (roadmap decision 31; envelopes.md E1/E4; delivery.md D14).

mod attempt;
mod authority;
mod finish;
mod log;
mod outbound;
mod pending;
mod signal;
mod state;
mod timers;
mod turn;
mod wire;

use attempt::reserve;

use authority::{Direct, group_for, own_chat, validate};
pub(crate) use log::Changes as CallChanges;
pub(crate) use signal::Incoming;
pub(crate) use state::Calls;
use state::{Call, changed};
use turn::Problem;

use crate::codec::{b64url, random};
use crate::content::CallStep;
use crate::engine::Core;
use crate::outcome::{
    AnswerCall, CallSignalSent, CallStateResult, CallStateView, EndCall, EndReason, Event,
    MarkCall, StartCall,
};
use crate::session::Failure;

impl Core {
    pub async fn start_call(&self, chat_id: &str, video: bool) -> StartCall {
        self.refresh_ringing(None).await;
        let attempt = self
            .with_session(|session| {
                if session.agent.is_some() {
                    return Ok(Err(StartCall::NotAllowed));
                }
                if self.turn_unavailable() {
                    return Ok(Err(StartCall::NotSetUp));
                }
                if !self.calls_known() {
                    return Ok(Err(StartCall::CallsOff));
                }
                if *self.inner.lifecycle.borrow() || !session.owns_active_net(&session.net) {
                    return Ok(Err(StartCall::Failed));
                }
                let Some(chat) = own_chat(session, chat_id)? else {
                    return Ok(Err(StartCall::NotFound));
                };
                let group = group_for(session, &chat)?;
                Direct::inspect(session, &chat, &group)?;
                let mut book = self.inner.calls.0.lock().map_err(|_| Failure::State)?;
                book.prune();
                if book.active().is_some() {
                    return Ok(Err(StartCall::Busy));
                }
                let id = b64url(&random::<16>());
                let mut call = Call::outgoing(chat.id, &session.net, video);
                let attempt = reserve(self, session, &id, &mut call)?;
                self.arm_call(&id, &mut call, self.call_now());
                book.insert(id, call);
                Ok(Ok(attempt))
            })
            .await;
        let attempt = match attempt {
            Ok(Ok(attempt)) => attempt,
            Ok(Err(outcome)) => return outcome,
            Err(Failure::Policy) => return StartCall::NotAllowed,
            Err(_) => return StartCall::Failed,
        };
        let id = attempt.id.clone();
        match attempt.mint().await {
            Ok((ice_servers, _)) => StartCall::Ok {
                call_id: id,
                ice_servers,
            },
            Err(Problem::NotSetUp) => StartCall::NotSetUp,
            Err(Problem::NotAllowed) => StartCall::NotAllowed,
            Err(Problem::Unreachable { .. }) => StartCall::Unreachable,
            Err(Problem::RateLimited(retry_after)) => StartCall::RateLimited { retry_after },
            Err(Problem::Failed) => StartCall::Failed,
        }
    }

    pub async fn answer_call(&self, call_id: &str) -> AnswerCall {
        self.refresh_ringing(Some(call_id)).await;
        let attempt = self
            .with_session(|session| {
                let mut book = self.inner.calls.0.lock().map_err(|_| Failure::State)?;
                let Some(call) = book.calls.get_mut(call_id).filter(|call| {
                    call.state == CallStateView::RingingIn
                        && !call.minting
                        && call.own_net(&session.net)
                        && self.call_now() < call.deadline
                }) else {
                    return Ok(Err(AnswerCall::Gone));
                };
                if *self.inner.lifecycle.borrow() || !session.owns_active_net(&session.net) {
                    return Ok(Err(AnswerCall::Gone));
                }
                validate(session, &call.chat, call.peer)?;
                if self.calls_disabled() {
                    return Ok(Err(AnswerCall::NotSetUp));
                }
                Ok(Ok(reserve(self, session, call_id, call)?))
            })
            .await;
        let attempt = match attempt {
            Ok(Ok(attempt)) => attempt,
            Ok(Err(outcome)) => return outcome,
            Err(Failure::Policy) => return AnswerCall::Gone,
            Err(_) => return AnswerCall::Failed,
        };
        match attempt.mint().await {
            Ok((ice_servers, Some(offer))) => AnswerCall::Ok { ice_servers, offer },
            Err(Problem::NotSetUp) => AnswerCall::NotSetUp,
            Err(Problem::NotAllowed) => AnswerCall::Gone,
            Err(Problem::Unreachable { .. }) => AnswerCall::Unreachable,
            Err(Problem::RateLimited(retry_after)) => AnswerCall::RateLimited { retry_after },
            _ => AnswerCall::Failed,
        }
    }

    pub async fn send_call_signal(
        &self,
        call_id: &str,
        step: CallStep,
        payload: Option<String>,
    ) -> CallSignalSent {
        if step == CallStep::Hangup || !wire::valid_payload(step, payload.as_deref()) {
            return CallSignalSent::Invalid;
        }
        let outcome = self
            .with_session(|session| {
                let mut book = self.inner.calls.0.lock().map_err(|_| Failure::State)?;
                let Some(call) = book
                    .calls
                    .get_mut(call_id)
                    .filter(|call| call.live() && call.own_net(&session.net))
                else {
                    return Ok(CallSignalSent::Gone);
                };
                validate(session, &call.chat, call.peer)?;
                if self.calls_disabled()
                    || *self.inner.lifecycle.borrow()
                    || !session.owns_active_net(&session.net)
                    || call.state != CallStateView::Active && self.call_now() >= call.deadline
                {
                    return Ok(CallSignalSent::Gone);
                }
                let Some(wire) = call.prepare(call_id, step, payload) else {
                    return Ok(CallSignalSent::Invalid);
                };
                session.save(|tx| outbound::queue(tx, &call.chat, &wire, self.call_now()))?;
                call.sent(&wire);
                Ok(CallSignalSent::Queued)
            })
            .await;
        match outcome {
            Ok(CallSignalSent::Queued) => {
                self.inner.wake.notify_one();
                if step == CallStep::Answer {
                    self.emit(changed(call_id));
                }
                CallSignalSent::Queued
            }
            Ok(status) => status,
            Err(Failure::Policy) => CallSignalSent::Gone,
            Err(_) => CallSignalSent::Failed,
        }
    }

    pub async fn call_state(&self, call_id: &str) -> CallStateResult {
        self.refresh_ringing(Some(call_id)).await;
        let result = self
            .with_session(|session| {
                let mut book = self.inner.calls.0.lock().map_err(|_| Failure::State)?;
                book.prune();
                let Some(call) = book
                    .calls
                    .get_mut(call_id)
                    .filter(|call| call.own_net(&session.net))
                else {
                    return Ok(CallStateResult::Gone);
                };
                if *self.inner.lifecycle.borrow() {
                    return Ok(CallStateResult::Gone);
                }
                if call.live()
                    && (!session.owns_active_net(&session.net)
                        || validate(session, &call.chat, call.peer).is_err()
                        || call.state == CallStateView::RingingIn
                            && self.call_now() >= call.deadline)
                {
                    return Ok(CallStateResult::Gone);
                }
                let (call, signals) = call.view(call_id);
                Ok(CallStateResult::Ok { call, signals })
            })
            .await;
        result.unwrap_or(CallStateResult::Gone)
    }

    pub async fn end_call(&self, call_id: &str, reason: EndReason) -> EndCall {
        if !matches!(
            reason,
            EndReason::HungUp | EndReason::Declined | EndReason::Failed | EndReason::Unreachable
        ) {
            return EndCall::Gone;
        }
        self.refresh_ringing(Some(call_id)).await;
        self.finish_call(call_id, reason, None, true).await
    }

    pub async fn mark_call(&self, call_id: &str, connected: bool) -> MarkCall {
        if !connected {
            return match self.end_call(call_id, EndReason::Failed).await {
                EndCall::Ended => MarkCall::Ok,
                EndCall::Gone => MarkCall::Gone,
            };
        }
        let changed = self
            .with_session(|session| {
                if *self.inner.lifecycle.borrow() || !session.owns_active_net(&session.net) {
                    return Ok(None);
                }
                let mut book = self.inner.calls.0.lock().map_err(|_| Failure::State)?;
                let Some(call) = book
                    .calls
                    .get_mut(call_id)
                    .filter(|call| call.live() && call.own_net(&session.net))
                else {
                    return Ok(None);
                };
                validate(session, &call.chat, call.peer)?;
                if call.state == CallStateView::Active {
                    return Ok(Some(false));
                }
                Ok(call.mark_connected(self.call_now()).then_some(true))
            })
            .await;
        match changed {
            Ok(Some(updated)) => {
                if updated {
                    self.emit(state::changed(call_id));
                }
                MarkCall::Ok
            }
            _ => MarkCall::Gone,
        }
    }

    pub async fn active_call(&self) -> Option<String> {
        self.refresh_ringing(None).await;
        self.with_session(|session| {
            let mut book = self.inner.calls.0.lock().map_err(|_| Failure::State)?;
            book.prune();
            let Some((id, call)) = book.active() else {
                return Ok(None);
            };
            if *self.inner.lifecycle.borrow() {
                return Ok(None);
            }
            if !session.owns_active_net(&session.net)
                || !call.own_net(&session.net)
                || validate(session, &call.chat, call.peer).is_err()
                || call.state == CallStateView::RingingIn && self.call_now() >= call.deadline
            {
                return Ok(None);
            }
            Ok(Some(id.clone()))
        })
        .await
        .ok()
        .flatten()
    }

    pub(crate) fn invalidate_call(&self) -> Option<Event> {
        let mut book = self.inner.calls.0.lock().ok()?;
        book.busy.clear();
        let (id, call) = book.active()?;
        call.end(EndReason::Failed, None);
        Some(changed(id))
    }
}
