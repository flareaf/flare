//! Cancellable TURN mint and exact local acceptance (app.md F2–F4; E2).

use std::sync::Arc;

use tokio::sync::watch;

use super::CallChanges;
use super::authority::validate;
use super::log;
use super::state::{Call, changed};
use super::turn::{Problem, Schedule};
use crate::engine::Core;
use crate::notify::CallNotice;
use crate::outcome::{CallDirection, CallStateView, EndReason, IceServer};
use crate::session::{Failure, Net, Session};

pub(super) struct Attempt<'a> {
    core: &'a Core,
    pub(super) id: String,
    net: Arc<Net>,
    stop: watch::Receiver<()>,
    out: bool,
    armed: bool,
}

impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let updated = self.core.inner.calls.0.lock().is_ok_and(|mut book| {
            let Some(call) = book
                .calls
                .get_mut(&self.id)
                .filter(|call| call.live() && call.minting && call.own_net(&self.net))
            else {
                return false;
            };
            call.minting = false;
            if self.out {
                call.end(EndReason::Failed, None);
            }
            self.out
        });
        if updated {
            self.core.emit(changed(&self.id));
        }
    }
}

impl Attempt<'_> {
    pub(super) async fn mint(mut self) -> Result<(Vec<IceServer>, Option<String>), Problem> {
        let (mint, received) = tokio::select! {
            biased;
            _ = self.stop.changed() => return Err(if self.out { Problem::Failed } else { Problem::NotAllowed }),
            result = self.core.fresh_relay(&self.net) => result?,
        };
        let schedule = Schedule::new(&received, mint.ttl);
        let servers = mint.servers.clone();
        let (offer, changes) = self
            .core
            .with_session(|session| {
                let (offer, dismissed) = {
                    let mut book = self.core.inner.calls.0.lock().map_err(|_| Failure::State)?;
                    let call = book
                        .calls
                        .get_mut(&self.id)
                        .filter(|call| call.live() && call.minting && call.own_net(&self.net))
                        .ok_or(Failure::Policy)?;
                    let now = self.core.call_now();
                    if !session.owns_active_net(&self.net)
                        || *self.core.inner.lifecycle.borrow()
                        || self.core.calls_disabled()
                        || now >= call.deadline
                    {
                        return Err(Failure::Policy);
                    }
                    validate(session, &call.chat, call.peer)?;
                    let mut dismissed = None;
                    let offer = if self.out {
                        None
                    } else {
                        if session.save(|tx| log::retire(tx, &call.chat, &self.id, now))? {
                            dismissed =
                                Some(CallNotice::dismiss(call.chat.clone(), self.id.clone()));
                        }
                        call.state = CallStateView::Connecting;
                        self.core.arm_call(&self.id, call, now);
                        call.ringing_offer.take()
                    };
                    call.minting = false;
                    call.relay = Some(schedule.relay(mint.servers));
                    (offer, dismissed)
                };
                let changes = self.core.queue_call_changes(
                    session,
                    CallChanges {
                        events: vec![changed(&self.id)],
                        notices: dismissed.into_iter().collect(),
                    },
                );
                Ok((offer, changes))
            })
            .await
            .map_err(|error| match error {
                Failure::Policy if !self.out => Problem::NotAllowed,
                _ => Problem::Failed,
            })?;
        self.armed = false;
        self.core
            .arm_turn(self.id.clone(), self.stop.clone(), schedule);
        self.core.publish_call_changes(changes);
        Ok((servers, offer))
    }
}

pub(super) fn reserve<'a>(
    core: &'a Core,
    session: &Session,
    id: &str,
    call: &mut Call,
) -> Result<Attempt<'a>, Failure> {
    let stop = call.stop.as_ref().ok_or(Failure::State)?.subscribe();
    call.minting = true;
    Ok(Attempt {
        core,
        id: id.to_owned(),
        net: Arc::clone(&session.net),
        stop,
        out: call.direction == CallDirection::Out,
        armed: true,
    })
}
