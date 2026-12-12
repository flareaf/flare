//! Delete the account through its cell's operations, this device last
//! (roadmap decision 38; docs/guidelines/app.md F2–F3 and envelopes.md E2).
//! The key-transparency log keeps its entry (ARCHITECTURE.md D11).

#[cfg(test)]
mod tests;

use reqwest::Method;

use crate::Core;
use crate::account_erase::WipeMarker;
use crate::clock::unix_seconds;
use crate::engine::Loaded;
use crate::link::address_host;
use crate::lock::WriterLock;
use crate::net::{Client, NetError, Signer};
use crate::outcome::{AccountState, DeleteAccount, DeleteStep};
use crate::secrets::SecretError;
use crate::session::Failure;
use crate::store::{Store, account, deletion};

const FIRST: DeleteStep = DeleteStep::RevokeAgents;
const LAST: DeleteStep = DeleteStep::RemoveThisDevice;

struct Stopped {
    step: DeleteStep,
    cause: Cause,
}

enum Cause {
    Operation(Failure),
    Keychain(SecretError),
}

impl Stopped {
    fn at(step: DeleteStep, error: impl Into<Failure>) -> Self {
        Self {
            step,
            cause: Cause::Operation(error.into()),
        }
    }

    fn keychain(step: DeleteStep, error: SecretError) -> Self {
        Self {
            step,
            cause: Cause::Keychain(error),
        }
    }

    fn outcome(self) -> DeleteAccount {
        let step = self.step;
        match self.cause {
            Cause::Operation(Failure::Net(NetError::Unreachable)) => {
                DeleteAccount::Unreachable { step }
            }
            Cause::Operation(Failure::Net(error)) if error.status() == Some(429) => {
                DeleteAccount::RateLimited { step }
            }
            _ => DeleteAccount::Failed { step },
        }
    }
}

impl Core {
    /// The host may cancel its wait; the profile interlocks must still
    /// outlive a blocking keychain operation and the filesystem cleanup.
    pub async fn delete_account(&self) -> DeleteAccount {
        let core = self.clone();
        match tokio::spawn(async move { core.delete_account_inner().await }).await {
            Ok(Ok(true)) => DeleteAccount::Deleted,
            Ok(Ok(false)) => DeleteAccount::NoAccount,
            Ok(Err(stopped)) => stopped.outcome(),
            Err(_) => DeleteAccount::Failed {
                step: DeleteStep::Wipe,
            },
        }
    }

    async fn delete_account_inner(&self) -> Result<bool, Stopped> {
        let _change = self.inner.device_change.lock().await;
        let _pairing = self.inner.pairings.exclusive().await;
        {
            let (session, loaded) = self.session().await;
            match loaded {
                Loaded::Ready
                    if session.as_ref().is_some_and(|session| {
                        session.agent.is_none() && session.net.registered()
                    }) => {}
                Loaded::None => return Ok(false),
                Loaded::Unavailable if self.inner.erasure.pending() => {
                    let writer = session.writer().map_err(|_| wipe_failed())?;
                    drop(session);
                    self.finish_account_delete(writer).await?;
                    return Ok(true);
                }
                Loaded::Locked => return Err(Stopped::keychain(FIRST, SecretError::Locked)),
                _ => return Err(Stopped::at(FIRST, Failure::State)),
            }
        }
        self.revoke_agents_for_deletion()
            .await
            .map_err(|error| Stopped::at(FIRST, error))?;
        // Keep local handle and token issuers out until the session is sealed.
        let _handles = self.inner.key_log_turn.lock().await;
        self.free_handle_in_turn()
            .await
            .map_err(|error| Stopped::at(DeleteStep::DropHandle, error))?;
        let _invite = self.inner.invite_turn.lock().await;
        let _reach = self.inner.reach_lock.lock().await;
        self.delete_all_reach()
            .await
            .map_err(|error| Stopped::at(DeleteStep::DeleteReach, error))?;
        // The device-change turn spans unregistering, arming and final removal.
        self.unregister_push_in_turn()
            .await
            .map_err(|error| Stopped::at(DeleteStep::UnregisterPush, error))?;
        self.leave_groups_for_deletion()
            .await
            .map_err(|error| Stopped::at(DeleteStep::LeaveGroups, error))?;
        self.remove_other_devices_for_deletion()
            .await
            .map_err(|error| Stopped::at(DeleteStep::RemoveOtherDevices, error))?;
        let writer = self
            .arm_self_removal()
            .await
            .map_err(|error| Stopped::at(LAST, error))?;
        drop((_handles, _invite, _reach));
        self.finish_account_delete(writer).await?;
        Ok(true)
    }

    async fn arm_self_removal(&self) -> Result<WriterLock, Failure> {
        let _flush = self.inner.flush_lock.lock().await;
        let mut held = self.inner.session.lock().await;
        let session = held.as_mut().ok_or(Failure::State)?;
        let own = session.account()?.device_id.ok_or(Failure::State)?;
        if !session.net.registered() || session.net.device_id().as_deref() != Some(own.as_str()) {
            return Err(Failure::State);
        }
        let notices = session.save(|tx| {
            deletion::start(tx, unix_seconds(), &own)?;
            deletion::mark_self_sent(tx, &own)?;
            crate::notify::CallNotice::clear_pending(tx)
        })?;
        let notices = self.project_call_notices(session, notices);
        self.queue_call_notifications(session, notices);
        self.inner.erasure.set_pending(true);
        session.net.set_access_lost(true);
        #[cfg(feature = "private-link-previews")]
        self.inner.previews.clear();
        let writer = session.store.writer();
        *held = None;
        drop(held);
        self.deliver_call_notifications();
        if let Some(event) = self.invalidate_call() {
            self.emit(event);
        }
        Ok(writer)
    }

    /// Called by the host's account load after it drops the session lock.
    /// Worker loads never initiate deletion or contend for the wipe turn.
    pub(crate) async fn resume_account_delete(&self, writer: WriterLock) -> AccountState {
        let core = self.clone();
        match tokio::spawn(async move {
            let Ok(_change) = core.inner.device_change.try_lock() else {
                return AccountState::Unavailable;
            };
            match core.finish_account_delete(writer).await {
                Ok(()) => AccountState::None,
                Err(Stopped {
                    cause: Cause::Keychain(SecretError::Locked),
                    ..
                }) => AccountState::Locked,
                Err(_) => AccountState::Unavailable,
            }
        })
        .await
        {
            Ok(state) => state,
            Err(_) => AccountState::Unavailable,
        }
    }

    /// All callers hold `device_change`. Keep the session and all writers
    /// excluded until the marker is settled, including across keychain I/O.
    async fn finish_account_delete(&self, writer: WriterLock) -> Result<(), Stopped> {
        let mut link = self.inner.joining.exclusive().await;
        let mut publication = self.inner.publication.lock().await;
        let _history = self.inner.history_turn.lock().await;
        let _flush = self.inner.flush_lock.lock().await;
        let _cell = self.inner.cell_refresh.lock().await;
        let _pause = self.inner.erasure.pause();
        #[cfg(feature = "private-link-previews")]
        self.inner.previews.clear();
        let _media = self.inner.erasure.media_files.write().await;
        let session = self.inner.session.lock().await;
        if !self.inner.erasure.pending() {
            // A concurrent account read observed the marker but another
            // erase completed before this read acquired the operation turn.
            return if session.is_none() {
                Ok(())
            } else {
                Err(wipe_failed())
            };
        }
        let marker = WipeMarker::for_dir(&self.inner.settings.data_dir);
        if !marker.exists().map_err(|_| wipe_failed())? {
            self.confirm_self_removal(&writer).await?;
        }
        marker.begin().map_err(|_| wipe_failed())?;
        self.inner.intakes.clear().map_err(|_| wipe_failed())?;
        self.inner.joining.discard().await;
        *link = None;
        *publication = None;
        marker
            .remove_account_files(&writer)
            .map_err(|_| wipe_failed())?;
        self.persist_signup_choice(&session, None)
            .map_err(|_| wipe_failed())?;
        self.forget_account_keys()
            .await
            .map_err(|error| Stopped::keychain(DeleteStep::Wipe, error))?;
        marker.finish().map_err(|_| wipe_failed())?;
        self.inner.erasure.set_pending(false);
        self.account_erased().await;
        Ok(())
    }

    async fn confirm_self_removal(&self, writer: &WriterLock) -> Result<(), Stopped> {
        let vault = self
            .read_vault()
            .await
            .map_err(|error| Stopped::keychain(LAST, error))?
            .ok_or_else(|| Stopped::at(LAST, Failure::State))?;
        let path = self.db_path();
        if !path.is_file() {
            return Err(Stopped::at(LAST, Failure::Store));
        }
        let mut store = Store::open_locked(&path, &vault.store_key, writer)
            .map_err(|error| Stopped::at(LAST, error))?;
        let (held, account) = deletion::state(store.conn())
            .and_then(|held| Ok(held.zip(account::get(store.conn())?)))
            .map_err(|error| Stopped::at(LAST, error))?
            .ok_or_else(|| Stopped::at(LAST, Failure::State))?;
        if account.device_id.as_deref() != Some(held.device_id.as_str())
            || address_host(&held.device_id) != Some(account.cell_host.as_str())
        {
            return Err(Stopped::at(LAST, Failure::State));
        }
        if !held.confirmed {
            let client = Client::new(self.account_cell(&account))
                .map_err(|error| Stopped::at(LAST, error))?;
            let signer = Signer {
                key: &vault.device,
                keyid: &held.device_id,
            };
            let path = format!("/v1/devices/{}", held.device_id);
            // Fresh challenges distinguish a refused unsigned request. Only
            // this journal-bound DELETE can treat signature refusal as done.
            match client.signed_fresh(&signer, Method::DELETE, &path).await {
                Ok(reply) if reply.status == 204 && reply.body.is_empty() => (),
                Err(error)
                    if error.signature_refused()
                        || (error.status() == Some(404) && error.code() == Some("device")) => {}
                Ok(_) => return Err(Stopped::at(LAST, NetError::Unexpected)),
                Err(error) => return Err(Stopped::at(LAST, error)),
            }
            store
                .tx(|tx| deletion::confirm(tx, &held.device_id))
                .map_err(|_| wipe_failed())?;
        }
        Ok(())
    }
}

fn wipe_failed() -> Stopped {
    Stopped::at(DeleteStep::Wipe, Failure::Store)
}
