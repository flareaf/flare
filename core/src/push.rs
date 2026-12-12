//! Device push registration (docs/app-push.md; docs/guidelines/push.md P3–P6;
//! docs/guidelines/envelopes.md E2–E3).

mod types;

pub use types::{PushProvider, RegisterPush, UnregisterPush};

use std::sync::Arc;

use reqwest::Method;
use serde::Serialize;

use crate::clock::unix_seconds;
use crate::engine::{Core, Loaded};
use crate::net::{Body, NetError};
use crate::session::{Failure, Net, Session};
use crate::store::push::{self, Target};

#[derive(Serialize)]
struct Registration<'a> {
    provider: PushProvider,
    target: &'a str,
}

enum Intent<'a> {
    Register(PushProvider, &'a str),
    Unregister,
    Sync,
}

enum Action {
    Put(Body<'static>),
    Delete,
}

enum Prepared {
    Send(Arc<Net>, String, Action),
    Done(RegisterPush),
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Generation {
    identity: [u8; 32],
    subject: [u8; 32],
}

impl Generation {
    fn of(session: &Session) -> Self {
        Self {
            identity: session.identity,
            subject: session.net.subject_key(),
        }
    }
}

impl Core {
    /// Every native handover, including an unchanged target, requests a PUT.
    pub async fn register_push(&self, provider: PushProvider, target: &str) -> RegisterPush {
        if !provider.valid(target) {
            return RegisterPush::Invalid;
        }
        let Ok(generation) = self
            .with_session(|session| Ok(Generation::of(session)))
            .await
        else {
            return RegisterPush::Failed;
        };
        let turn = Arc::clone(&self.inner.device_change).lock_owned().await;
        let core = self.clone();
        let target = target.to_owned();
        tokio::spawn(async move {
            let _turn = turn;
            match core
                .apply_push(Intent::Register(provider, &target), Some(generation))
                .await
            {
                Ok(Some(result)) => result,
                Ok(None) => RegisterPush::Failed,
                Err(error) => registration_failure(error),
            }
        })
        .await
        .unwrap_or(RegisterPush::Failed)
    }

    pub async fn unregister_push(&self) -> UnregisterPush {
        let Ok(generation) = self
            .with_session(|session| Ok(Generation::of(session)))
            .await
        else {
            return UnregisterPush::Failed;
        };
        let turn = Arc::clone(&self.inner.device_change).lock_owned().await;
        let core = self.clone();
        match tokio::spawn(async move {
            let _turn = turn;
            core.apply_push(Intent::Unregister, Some(generation))
                .await
                .map(|_| ())
        })
        .await
        {
            Ok(Ok(())) => UnregisterPush::Unregistered,
            Ok(Err(Failure::Net(NetError::Unreachable))) => UnregisterPush::Unreachable,
            _ => UnregisterPush::Failed,
        }
    }

    /// The deletion runner already holds the device-change turn and must
    /// retain it through arming the signing device's removal.
    pub(crate) async fn unregister_push_in_turn(&self) -> Result<(), Failure> {
        self.apply_push(Intent::Unregister, None).await.map(|_| ())
    }

    pub(crate) async fn sync_push(&self) {
        let now = i64::try_from(unix_seconds()).unwrap_or(i64::MAX);
        if !matches!(
            self.with_session(|session| {
                Ok(session.agent.is_none()
                    && push::due(
                        session.store.conn(),
                        session.net.device_id().as_deref(),
                        now,
                    )?)
            })
            .await,
            Ok(true)
        ) {
            return;
        }
        // Pause can cancel the mailbox connect, not a signed mutation that
        // has already started. The task owns its turn through bookkeeping.
        let turn = Arc::clone(&self.inner.device_change).lock_owned().await;
        let core = self.clone();
        let _ = tokio::spawn(async move {
            let _turn = turn;
            let _ = core.apply_push(Intent::Sync, None).await;
        })
        .await;
    }

    async fn apply_push(
        &self,
        intent: Intent<'_>,
        expected: Option<Generation>,
    ) -> Result<Option<RegisterPush>, Failure> {
        let (prepared, generation) = self
            .with_session(|session| {
                let generation = Generation::of(session);
                if expected.is_some_and(|expected| generation != expected) {
                    return Err(Failure::State);
                }
                Ok((prepare(session, intent)?, generation))
            })
            .await?;
        let (net, device, action) = match prepared {
            Prepared::Done(outcome) => return Ok(Some(outcome)),
            Prepared::Send(net, device, action) => (net, device, action),
        };
        let path = format!("/v1/devices/{device}/push");
        match action {
            Action::Put(body) => {
                let result = match net
                    .signed_for(&device, Method::PUT, &path, Some(body), &[])
                    .await
                {
                    Ok(reply) if reply.status == 204 && reply.body.is_empty() => {
                        RegisterPush::Registered
                    }
                    Ok(_) => RegisterPush::Failed,
                    Err(error) => registration_failure(error),
                };
                match result {
                    RegisterPush::Registered => {
                        self.finish_push(generation, &device, |session| {
                            session.save(|tx| push::accepted(tx))
                        })
                        .await?
                    }
                    RegisterPush::Invalid => {
                        self.finish_push(generation, &device, |session| {
                            session.save(|tx| push::forget_token(tx))
                        })
                        .await?
                    }
                    RegisterPush::RateLimited { retry_after } => {
                        let at = retry_timestamp(retry_after);
                        self.finish_push(generation, &device, |session| {
                            session.save(|tx| push::wait_until(tx, at))
                        })
                        .await?;
                    }
                    _ => (),
                }
                Ok(Some(result))
            }
            Action::Delete => {
                match net
                    .signed_for(&device, Method::DELETE, &path, None, &[])
                    .await
                {
                    Ok(reply) if reply.status == 204 && reply.body.is_empty() => {
                        self.finish_push(generation, &device, |session| {
                            session.save(|tx| push::delete(tx))
                        })
                        .await?;
                    }
                    Ok(_) => return Err(NetError::Unexpected.into()),
                    Err(Failure::Net(error)) if error.status() == Some(429) => {
                        let at = retry_timestamp(error.retry_after());
                        self.finish_push(generation, &device, |session| {
                            session.save(|tx| push::wait_until(tx, at))
                        })
                        .await?;
                        return Err(error.into());
                    }
                    Err(error) => return Err(error),
                }
                Ok(None)
            }
        }
    }

    // Do not hold the SQLCipher writer across a network request. A paused
    // app releases it for the headless drain and can finish after resume.
    async fn finish_push(
        &self,
        generation: Generation,
        device: &str,
        save: impl FnOnce(&mut Session) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        let mut lifecycle = self.inner.lifecycle.subscribe();
        loop {
            lifecycle
                .wait_for(|paused| !*paused)
                .await
                .map_err(|_| Failure::State)?;
            let (mut held, loaded) = self.session().await;
            if *lifecycle.borrow() {
                continue;
            }
            let (Loaded::Ready, Some(session)) = (loaded, held.as_mut()) else {
                return Err(Failure::State);
            };
            if Generation::of(session) != generation
                || session.net.device_id().as_deref() != Some(device)
            {
                return Err(Failure::State);
            }
            return save(session);
        }
    }
}

fn prepare(session: &mut Session, intent: Intent<'_>) -> Result<Prepared, Failure> {
    if session.agent.is_some() {
        return Err(Failure::State);
    }
    if let Intent::Register(provider, target) = intent {
        session.save(|tx| push::put(tx, provider, target))?;
    }
    let Some(row) = push::get(session.store.conn())? else {
        return Ok(Prepared::Done(RegisterPush::Pending));
    };
    if row.removing || matches!(intent, Intent::Unregister) {
        return prepare_delete(session, &row);
    }
    let (Some((provider, target)), Some(device)) = (row.token, session.net.device_id()) else {
        return Ok(Prepared::Done(RegisterPush::Pending));
    };
    if row.device.as_deref() == Some(device.as_str()) {
        if row.accepted {
            return Ok(Prepared::Done(RegisterPush::Registered));
        }
        if let Some(wait) = remaining(row.retry_at) {
            return Ok(Prepared::Done(RegisterPush::RateLimited {
                retry_after: Some(wait),
            }));
        }
    } else {
        // A lost reply may have registered the target. Record which
        // signing generation will need to unregister it.
        session.save(|tx| push::bind(tx, &device))?;
    }
    let body = Body::json(&Registration {
        provider,
        target: &target,
    })?;
    Ok(Prepared::Send(
        Arc::clone(&session.net),
        device,
        Action::Put(body),
    ))
}

fn prepare_delete(session: &mut Session, row: &Target) -> Result<Prepared, Failure> {
    let device = session.net.device_id();
    let Some(device) = device.filter(|id| row.device.as_ref() == Some(id)) else {
        session.save(|tx| push::delete(tx))?;
        return Ok(Prepared::Done(RegisterPush::Pending));
    };
    if row.removing {
        if let Some(wait) = remaining(row.retry_at) {
            return Err(NetError::Refused {
                status: 429,
                code: Some("rate_limited".to_owned()),
                retry_after: Some(wait),
            }
            .into());
        }
    } else {
        session.save(|tx| push::removing(tx))?;
    }
    Ok(Prepared::Send(
        Arc::clone(&session.net),
        device,
        Action::Delete,
    ))
}

fn remaining(at: Option<i64>) -> Option<u64> {
    let wait = u64::try_from(at?).ok()?.saturating_sub(unix_seconds());
    (wait > 0).then_some(wait)
}

fn retry_timestamp(retry_after: Option<u64>) -> i64 {
    let at = unix_seconds().saturating_add(retry_after.unwrap_or(60));
    i64::try_from(at).unwrap_or(i64::MAX)
}

fn registration_failure(error: Failure) -> RegisterPush {
    match error {
        Failure::Net(NetError::Unreachable) => RegisterPush::Unreachable,
        Failure::Net(error) if error.is(422, "push_target_invalid") => RegisterPush::Invalid,
        Failure::Net(error) if error.is(422, "push_provider_not_set_up") => RegisterPush::NotSetUp,
        Failure::Net(error) if error.is(503, "push_target_unavailable") => RegisterPush::Pending,
        Failure::Net(error) if error.status() == Some(429) => RegisterPush::RateLimited {
            retry_after: error.retry_after(),
        },
        _ => RegisterPush::Failed,
    }
}

#[cfg(test)]
mod tests;
