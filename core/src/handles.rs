//! Take, free and verify handles (ARCHITECTURE.md D3, D11; keys.md K5–K7).
//! A directory refusal or a bare absence never becomes a binding decision.

pub(crate) mod account;
pub(crate) mod contacts;
pub(crate) mod gate;
mod log;
mod shared;

use std::sync::Arc;
use std::time::Duration;

use zeroize::Zeroizing;

use crate::clock::unix_seconds;
use crate::engine::Core;
use crate::keylog;
use crate::net::{NetError, handles::valid_handle};
use crate::outcome::{CheckHandle, DropHandle, Event, LookupHandle, MyHandle, TakeHandle};
use crate::session::{Failure, Net};
use crate::store::keylog::{self as store, Watch};

const UPKEEP: Duration = Duration::from_secs(600);
const AFTER_WRITE: Duration = Duration::from_secs(15);

pub(crate) fn normalized(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let handle = trimmed
        .strip_prefix('@')
        .unwrap_or(trimmed)
        .to_ascii_lowercase();
    valid_handle(&handle).then_some(handle)
}

fn take_failure(error: Failure) -> TakeHandle {
    match error {
        Failure::Unverified => TakeHandle::Unverified,
        Failure::Net(NetError::Unreachable) => TakeHandle::Unreachable,
        Failure::Net(net) => match net.status() {
            Some(409) => TakeHandle::Unavailable,
            Some(422) => TakeHandle::Invalid,
            Some(429) => TakeHandle::RateLimited,
            _ => TakeHandle::Failed,
        },
        _ => TakeHandle::Failed,
    }
}

fn drop_failure(error: Failure) -> DropHandle {
    match error {
        Failure::Net(NetError::Unreachable) => DropHandle::Unreachable,
        Failure::Net(net) if net.status() == Some(429) => DropHandle::RateLimited,
        _ => DropHandle::Failed,
    }
}

fn lookup_failure(error: Failure) -> LookupHandle {
    match error {
        Failure::Unverified => LookupHandle::Unverified,
        Failure::Net(NetError::Unreachable) => LookupHandle::Unreachable,
        Failure::Net(net) => match net.status() {
            Some(429) => LookupHandle::RateLimited,
            _ => LookupHandle::Failed,
        },
        _ => LookupHandle::Failed,
    }
}

impl Core {
    /// Advisory only: a lookup says what the settled head currently shows.
    /// It gives no authority to use a binding or guarantee a later take.
    pub async fn check_handle(&self, raw: &str) -> CheckHandle {
        let Some(handle) = normalized(raw) else {
            return CheckHandle::Invalid;
        };
        // A registered account checks its own directory, where a take writes.
        let cell = match self.published_cell().await {
            Some(cell) => cell,
            None => self.signup_cell(),
        };
        let result = async {
            let client = crate::net::Client::new(cell)?;
            client.handle_exists(&handle).await
        }
        .await;
        match result {
            Ok(true) => CheckHandle::Taken,
            Ok(false) => CheckHandle::Free,
            Err(NetError::Unreachable) => CheckHandle::Unreachable,
            Err(_) => CheckHandle::Failed,
        }
    }

    pub async fn handle(&self) -> MyHandle {
        self.with_session(|session| {
            if session.agent.is_some() {
                return Err(Failure::Policy);
            }
            Ok(store::active_handle(session.store.conn())?
                .map_or(MyHandle::None, |handle| MyHandle::Held { handle }))
        })
        .await
        .unwrap_or(MyHandle::Failed)
    }

    pub async fn take_handle(&self, raw: &str) -> TakeHandle {
        let Some(handle) = normalized(raw) else {
            return TakeHandle::Invalid;
        };
        match self.take_verified(&handle).await {
            Ok(()) => TakeHandle::Taken { handle },
            Err(error) => take_failure(error),
        }
    }

    async fn take_verified(&self, handle: &str) -> Result<(), Failure> {
        let _turn = self.inner.key_log_turn.lock().await;
        let net = self.directory_net().await?;
        let prior = self
            .with_session(|session| {
                if !session.owns_active_net(&net) {
                    return Err(Failure::State);
                }
                Ok(store::handle_state(session.store.conn())?)
            })
            .await?;
        // A verified baseline precedes the PUT; a newer head could hide
        // a leaf inserted between the two operations.
        let base = log::advance(self, &net, None).await?;
        let opening = self.handle_opening(&net, handle).await?;
        let answer = net.take_handle(handle, &opening).await?;
        let slot = log::trust(&base)?
            .taken_slot(&answer, handle)
            .ok_or(Failure::Unverified)?;
        let watch = Watch {
            handle: handle.to_owned(),
            slot,
            from: base.kept.size,
        };
        let changed = self
            .with_session(|session| {
                if !session.owns_active_net(&net) {
                    return Err(Failure::State);
                }
                session.save(|tx| {
                    let changed = store::record_take(tx, &prior, &watch, unix_seconds())?;
                    if changed {
                        shared::queue(tx, prior.acts.len())?;
                    }
                    Ok(changed)
                })
            })
            .await?;
        if changed {
            self.handle_changed();
        }
        Ok(())
    }

    pub async fn drop_handle(&self) -> DropHandle {
        match self.free_verified().await {
            Ok(true) => DropHandle::Dropped,
            Ok(false) => DropHandle::NoHandle,
            Err(error) => drop_failure(error),
        }
    }

    async fn free_verified(&self) -> Result<bool, Failure> {
        let _turn = self.inner.key_log_turn.lock().await;
        self.free_handle_in_turn().await
    }

    /// The caller holds the directory mutation turn.
    pub(crate) async fn free_handle_in_turn(&self) -> Result<bool, Failure> {
        let net = self.directory_net().await?;
        let prior = self
            .with_session(|session| {
                if !session.owns_active_net(&net) {
                    return Err(Failure::State);
                }
                Ok(store::handle_state(session.store.conn())?)
            })
            .await?;
        let Some(handle) = &prior.active else {
            return Ok(false);
        };
        let opening = self.handle_opening(&net, handle).await?;
        net.drop_handle(handle, &opening).await?;
        let changed = self
            .with_session(|session| {
                if !session.owns_active_net(&net) {
                    return Err(Failure::State);
                }
                session.save(|tx| {
                    let changed = store::record_free(tx, &prior, unix_seconds())?;
                    if changed {
                        shared::queue(tx, prior.acts.len())?;
                    }
                    Ok(changed)
                })
            })
            .await?;
        if changed {
            self.handle_changed();
        }
        Ok(changed)
    }

    pub async fn lookup_handle(&self, raw: &str) -> LookupHandle {
        let Some(handle) = normalized(raw) else {
            return LookupHandle::Invalid;
        };
        let _turn = self.inner.key_log_turn.lock().await;
        let result = async {
            let net = self.directory_net().await?;
            let found = contacts::lookup(self, &net, &handle).await?;
            Ok(
                found.map_or(LookupHandle::NotFound, |contact_id| LookupHandle::Found {
                    handle,
                    contact_id,
                }),
            )
        }
        .await;
        result.unwrap_or_else(lookup_failure)
    }

    pub(crate) async fn key_log_upkeep(&self) {
        let _turn = self.inner.key_log_turn.lock().await;
        if let Ok(net) = self.directory_net().await
            && log::advance(self, &net, None).await.is_ok()
        {
            contacts::refresh_due(self, &net).await;
        }
    }

    pub(crate) async fn run_key_log(&self) {
        let mut ticks = tokio::time::interval(UPKEEP);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = ticks.tick() => {},
                _ = self.inner.key_log_wake.notified() => tokio::time::sleep(AFTER_WRITE).await,
            }
            self.key_log_upkeep().await;
        }
    }

    fn handle_changed(&self) {
        self.inner.wake.notify_one();
        self.inner.key_log_wake.notify_one();
        self.emit(Event::ChatsChanged);
    }

    pub(super) async fn directory_net(&self) -> Result<Arc<Net>, Failure> {
        self.with_session(|session| {
            if session.agent.is_some() || !session.net.registered() {
                return Err(Failure::Policy);
            }
            Ok(Arc::clone(&session.net))
        })
        .await
    }

    async fn handle_opening(
        &self,
        net: &Net,
        handle: &str,
    ) -> Result<Zeroizing<[u8; 32]>, Failure> {
        let vault = self
            .read_vault()
            .await
            .map_err(|_| Failure::State)?
            .ok_or(Failure::State)?;
        self.with_session(|session| {
            if !session.owns_active_net(net)
                || session.identity != vault.identity.verifying_key().to_bytes()
            {
                return Err(Failure::State);
            }
            Ok(())
        })
        .await?;
        keylog::opening(vault.identity.as_bytes(), handle)
            .map(Zeroizing::new)
            .ok_or(Failure::State)
    }
}
