//! Fresh signed TURN credentials and one cancellable renewal loop per call
//! (delivery.md D14; ARCHITECTURE.md §7; app.md F2–F4).

use std::sync::Arc;
use std::time::Duration;

use reqwest::Method;
use serde::Deserialize;
use tokio::sync::watch;
use tokio::time::Instant;

use super::authority;
use super::state::changed;
use crate::engine::Core;
use crate::net::NetError;
use crate::outcome::{IceServer, TurnOutcome};
use crate::session::{Failure, Net};

const PATH: &str = "/v1/calls/turn-credentials";
const MAX_TTL: u32 = 3600;
const RETRY: Duration = Duration::from_secs(30);

pub(super) enum Problem {
    NotSetUp,
    NotAllowed,
    Unreachable { retryable: bool },
    RateLimited(Option<u64>),
    Failed,
}

pub(super) struct Mint {
    pub servers: Vec<IceServer>,
    pub ttl: u32,
}

pub(super) struct Relay {
    pub servers: Vec<IceServer>,
    expires: Deadline,
}

impl Relay {
    pub fn expired(&self) -> bool {
        self.expires.due()
    }
}

#[derive(Clone)]
pub(super) enum Deadline {
    Monotonic(Instant),
    #[cfg(any(test, feature = "test-clock"))]
    Fixture(crate::clock::MaintenanceClock, u64),
}

impl Deadline {
    fn after(&self, delay: Duration) -> Self {
        match self {
            Self::Monotonic(at) => Self::Monotonic(*at + delay),
            #[cfg(any(test, feature = "test-clock"))]
            Self::Fixture(clock, at) => {
                Self::Fixture(clock.clone(), at.saturating_add(delay.as_secs()))
            }
        }
    }

    fn due(&self) -> bool {
        match self {
            Self::Monotonic(at) => Instant::now() >= *at,
            #[cfg(any(test, feature = "test-clock"))]
            Self::Fixture(clock, at) => clock.now() >= *at,
        }
    }

    fn before(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Monotonic(a), Self::Monotonic(b)) => a < b,
            #[cfg(any(test, feature = "test-clock"))]
            (Self::Fixture(_, a), Self::Fixture(_, b)) => a < b,
            #[cfg(any(test, feature = "test-clock"))]
            _ => false,
        }
    }

    async fn wait(self) {
        match self {
            Self::Monotonic(at) => tokio::time::sleep_until(at).await,
            #[cfg(any(test, feature = "test-clock"))]
            Self::Fixture(clock, at) => clock.wait_until(at).await,
        }
    }
}

pub(super) struct Schedule {
    renew: Deadline,
    expire: Deadline,
}

impl Schedule {
    pub fn new(received: &Deadline, ttl: u32) -> Self {
        let ttl = Duration::from_secs(u64::from(ttl));
        Self {
            renew: received.after(renew_after(ttl)),
            expire: received.after(ttl),
        }
    }

    pub fn relay(&self, servers: Vec<IceServer>) -> Relay {
        Relay {
            servers,
            expires: self.expire.clone(),
        }
    }
}

fn renew_after(ttl: Duration) -> Duration {
    ttl.saturating_sub(Duration::from_secs(120)).max(ttl / 2)
}

#[derive(Deserialize)]
struct Reply {
    urls: Vec<String>,
    username: String,
    credential: String,
    ttl: u32,
}

impl Reply {
    fn usable(mut self) -> Result<Mint, Problem> {
        self.urls.retain(|url| {
            ["stun:", "turn:", "turns:"].iter().any(|scheme| {
                url.strip_prefix(*scheme).is_some_and(|rest| {
                    !rest.is_empty()
                        && rest.len() <= 512
                        && rest.bytes().all(|b| b.is_ascii_graphic())
                })
            })
        });
        if self.urls.is_empty()
            || self.urls.len() > 16
            || self.username.is_empty()
            || self.username.len() > 1024
            || self.credential.is_empty()
            || self.credential.len() > 1024
            || !(1..=MAX_TTL).contains(&self.ttl)
        {
            return Err(Problem::Failed);
        }
        Ok(Mint {
            servers: vec![IceServer {
                urls: self.urls,
                username: self.username,
                credential: self.credential,
            }],
            ttl: self.ttl,
        })
    }
}

fn classify(error: Failure) -> Problem {
    match error {
        Failure::Net(NetError::Refused {
            status: 503,
            code: Some(code),
            ..
        }) if code == "calls_not_set_up" => Problem::NotSetUp,
        Failure::Net(NetError::Refused {
            status: 503,
            code: Some(code),
            ..
        }) if code == "relay_provider_unavailable" => Problem::Unreachable { retryable: true },
        Failure::Net(NetError::Refused {
            status: 429,
            retry_after,
            ..
        }) => Problem::RateLimited(retry_after),
        Failure::Net(NetError::Refused {
            status: 403,
            code: Some(code),
            ..
        }) if code == "agents_may_not" => Problem::NotAllowed,
        Failure::Net(NetError::Unreachable) => Problem::Unreachable { retryable: false },
        _ => Problem::Failed,
    }
}

macro_rules! until_stopped {
    ($stop:ident, $work:expr) => {
        tokio::select! { biased; _ = $stop.changed() => return, result = $work => result }
    };
}

impl Core {
    /// Use fixture time for TURN only. No production clock override exists.
    #[cfg(any(test, feature = "test-clock"))]
    pub fn with_test_turn_clock(mut self, clock: crate::TestClock) -> Option<Self> {
        Arc::get_mut(&mut self.inner)?.turn_clock =
            Some(crate::clock::MaintenanceClock::with_test(clock));
        Some(self)
    }

    /// A direct signed mint for the current registered person; never cached.
    /// Call operations additionally require a live, eligible direct chat.
    pub async fn turn_credentials(&self) -> TurnOutcome {
        let net = self
            .with_session(|session| {
                if session.agent.is_some() {
                    return Err(Failure::Policy);
                }
                if !session.net.registered() {
                    return Err(Failure::State);
                }
                Ok(Arc::clone(&session.net))
            })
            .await;
        let net = match net {
            Ok(net) => net,
            Err(Failure::Policy) => return TurnOutcome::NotAllowed,
            Err(_) => return TurnOutcome::Failed,
        };
        if self.turn_unavailable() {
            return TurnOutcome::NotSetUp;
        }
        let mut lifecycle = self.inner.lifecycle.subscribe();
        if *lifecycle.borrow_and_update() {
            return TurnOutcome::Failed;
        }
        let result = tokio::select! {
            biased;
            _ = lifecycle.changed() => return TurnOutcome::Failed,
            result = self.fresh_relay(&net) => result,
        };
        if !matches!(
            self.with_session(|session| Ok(
                session.owns_active_net(&net) && !*self.inner.lifecycle.borrow()
            ))
            .await,
            Ok(true)
        ) {
            return TurnOutcome::Failed;
        }
        match result {
            Ok((Mint { servers, ttl }, _)) => TurnOutcome::Ok {
                ice_servers: servers,
                ttl,
            },
            Err(Problem::NotSetUp) => TurnOutcome::NotSetUp,
            Err(Problem::NotAllowed) => TurnOutcome::NotAllowed,
            Err(Problem::Unreachable { .. }) => TurnOutcome::Unreachable,
            Err(Problem::RateLimited(retry_after)) => TurnOutcome::RateLimited { retry_after },
            Err(Problem::Failed) => TurnOutcome::Failed,
        }
    }

    pub(super) async fn fresh_relay(&self, net: &Net) -> Result<(Mint, Deadline), Problem> {
        let result = net.signed(Method::POST, PATH, None, &[]).await;
        let received = self.turn_now();
        let reply = match result {
            Ok(reply) => reply,
            Err(error) => {
                self.verify_mailbox_refusal(net, &error).await;
                let problem = classify(error);
                if matches!(problem, Problem::NotSetUp) {
                    let changed = self
                        .with_session(|session| {
                            Ok(session.owns_active_net(net)
                                && self.set_turn_unavailable(net.client.cell()))
                        })
                        .await
                        .unwrap_or(false);
                    if changed {
                        self.emit(crate::outcome::Event::ServerInfoChanged);
                    }
                }
                return Err(problem);
            }
        };
        if reply.status != 201 || reply.body.len() > 32 * 1024 {
            return Err(Problem::Failed);
        }
        let mint = reply
            .json::<Reply>()
            .map_err(|_| Problem::Failed)?
            .usable()?;
        Ok((mint, received))
    }

    fn turn_now(&self) -> Deadline {
        #[cfg(any(test, feature = "test-clock"))]
        if let Some(clock) = &self.inner.turn_clock {
            return Deadline::Fixture(clock.clone(), clock.now());
        }
        Deadline::Monotonic(Instant::now())
    }

    pub(super) fn arm_turn(
        &self,
        id: String,
        mut stop: watch::Receiver<()>,
        mut schedule: Schedule,
    ) {
        let weak = Arc::downgrade(&self.inner);
        tokio::spawn(async move {
            loop {
                until_stopped!(stop, schedule.renew.clone().wait());
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let core = Core { inner };
                let first = until_stopped!(stop, core.renew(&id));
                let next = match first {
                    Err(problem) => {
                        let delay = match problem {
                            Problem::RateLimited(after) => {
                                Duration::from_secs(after.unwrap_or(0)).max(RETRY)
                            }
                            Problem::Unreachable { retryable: true } => RETRY,
                            _ => return,
                        };
                        if delay > Duration::from_secs(u64::from(MAX_TTL)) {
                            return;
                        }
                        let retry_at = core.turn_now().after(delay);
                        if !retry_at.before(&schedule.expire) {
                            return;
                        }
                        drop(core);
                        until_stopped!(stop, retry_at.wait());
                        let Some(inner) = weak.upgrade() else {
                            return;
                        };
                        if schedule.expire.due() {
                            return;
                        }
                        let core = Core { inner };
                        until_stopped!(stop, core.renew(&id))
                    }
                    other => other,
                };
                let Ok(next) = next else {
                    return;
                };
                schedule = next;
            }
        });
    }

    async fn renew(&self, id: &str) -> Result<Schedule, Problem> {
        if !self.calls_known() {
            return Err(Problem::NotSetUp);
        }
        let net = self
            .with_session(|session| {
                let book = self.inner.calls.0.lock().map_err(|_| Failure::State)?;
                let call = book
                    .calls
                    .get(id)
                    .filter(|call| call.live() && call.own_net(&session.net))
                    .ok_or(Failure::State)?;
                authority::validate(session, &call.chat, call.peer)?;
                Ok(Arc::clone(&session.net))
            })
            .await
            .map_err(|_| Problem::Failed)?;
        let (mint, received) = self.fresh_relay(&net).await?;
        let schedule = Schedule::new(&received, mint.ttl);
        self.with_session(|session| {
            let mut book = self.inner.calls.0.lock().map_err(|_| Failure::State)?;
            let call = book
                .calls
                .get_mut(id)
                .filter(|call| call.live() && call.own_net(&net))
                .ok_or(Failure::State)?;
            if !session.owns_active_net(&net)
                || !self.calls_known()
                || *self.inner.lifecycle.borrow()
            {
                return Err(Failure::State);
            }
            authority::validate(session, &call.chat, call.peer)?;
            call.relay = Some(schedule.relay(mint.servers));
            call.ice_rev = call.ice_rev.saturating_add(1);
            Ok(())
        })
        .await
        .map_err(|_| Problem::Failed)?;
        self.emit(changed(id));
        Ok(schedule)
    }
}

#[cfg(test)]
mod tests;
