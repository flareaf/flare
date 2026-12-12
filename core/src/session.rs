//! A loaded account: its store, its MLS state and its cell client, held by
//! one lock, and the one way to save an MLS change together with what came
//! of it (docs/guidelines/envelopes.md E2; docs/guidelines/delivery.md D2).

mod agent;
// Signed streamed reads, and the checked kind a receipt sends (D13).
mod signed;

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};

use ed25519_dalek::SigningKey;
use reqwest::Method;
use rusqlite::Transaction;
use tokio::sync::watch;
use zeroize::Zeroizing;

use crate::agent_card::{AgentCard, Role};
use crate::agents::scope::{Admit, admits_remembered};
use crate::clock::MaintenanceClock;
use crate::codec::b64url;
use crate::mls::{EngagementState, Mls, MlsError};
use crate::net::{Body, CellAddr, Client, NetError, Reply, Signer};
use crate::store::chats::{Chat, ChatState};
use crate::store::{Store, StoreError, account};
use crate::vault::Vault;

/// Why an operation stopped, before it is turned into an outcome.
#[derive(Debug)]
pub enum Failure {
    Store,
    Mls,
    Policy,
    Unverified,
    Net(NetError),
    /// The account is not in the state the operation needs.
    State,
}

impl From<StoreError> for Failure {
    fn from(_: StoreError) -> Failure {
        Failure::Store
    }
}

impl From<MlsError> for Failure {
    fn from(error: MlsError) -> Failure {
        match error {
            MlsError::Policy => Failure::Policy,
            _ => Failure::Mls,
        }
    }
}

impl From<NetError> for Failure {
    fn from(error: NetError) -> Failure {
        Failure::Net(error)
    }
}

/// What network work needs, shared outside the lock.
pub struct Net {
    pub client: Client,
    device: SigningKey,
    device_key: String,
    device_id: Mutex<Option<String>>,
    active_uploads: Mutex<HashSet<String>>,
    access_lost: watch::Sender<bool>,
    agent: Option<agent::AgentLink>,
}

pub(crate) struct UploadPermit<'a> {
    active: &'a Mutex<HashSet<String>>,
    transfer_id: &'a str,
}

impl Drop for UploadPermit<'_> {
    fn drop(&mut self) {
        if let Ok(mut active) = self.active.lock() {
            active.remove(self.transfer_id);
        }
    }
}

impl Net {
    pub fn new(
        cell: CellAddr,
        device: SigningKey,
        device_id: Option<String>,
    ) -> Result<Net, NetError> {
        Ok(Net {
            client: Client::new(cell)?,
            device_key: b64url(device.verifying_key().as_bytes()),
            device,
            device_id: Mutex::new(device_id),
            active_uploads: Mutex::new(HashSet::new()),
            access_lost: watch::channel(false).0,
            agent: None,
        })
    }

    /// Two callers cannot reserve or fill the same local transfer at once.
    pub(crate) fn claim_upload<'a>(&'a self, transfer_id: &'a str) -> Option<UploadPermit<'a>> {
        let mut active = self.active_uploads.lock().ok()?;
        if active.contains(transfer_id) {
            return None;
        }
        active.insert(transfer_id.to_owned());
        Some(UploadPermit {
            active: &self.active_uploads,
            transfer_id,
        })
    }

    pub fn device_id(&self) -> Option<String> {
        self.device_id.lock().ok().and_then(|id| id.clone())
    }

    pub(crate) fn access_lost(&self) -> bool {
        *self.access_lost.borrow()
    }

    pub(crate) fn set_access_lost(&self, lost: bool) {
        self.access_lost.send_if_modified(|held| {
            if *held == lost {
                return false;
            }
            *held = lost;
            true
        });
    }

    pub(crate) fn registered(&self) -> bool {
        !self.access_lost() && self.device_id.lock().is_ok_and(|id| id.is_some())
    }

    pub(crate) async fn suspended(&self) {
        let mut access = self.access_lost.subscribe();
        let _ = access.wait_for(|lost| *lost).await;
    }

    async fn while_active<T>(
        &self,
        operation: impl Future<Output = Result<T, NetError>>,
    ) -> Result<T, NetError> {
        tokio::select! {
            biased;
            () = self.suspended() => Err(NetError::AccessPaused),
            result = operation => result,
        }
    }

    pub(crate) async fn bearer(
        &self,
        method: Method,
        path: &str,
        token: &str,
        body: Option<Body<'_>>,
        headers: &[(&'static str, String)],
    ) -> Result<Reply, NetError> {
        self.while_active(self.client.bearer(method, path, token, body, headers))
            .await
    }

    pub(crate) async fn bearer_response(
        &self,
        path: &str,
        token: &str,
        headers: &[(&'static str, String)],
    ) -> Result<reqwest::Response, NetError> {
        self.while_active(self.client.bearer_response(path, token, headers))
            .await
    }

    /// Upload ids are capabilities even when the HTTP request is unsigned.
    pub(crate) async fn upload_request(
        &self,
        method: Method,
        path: &str,
        body: Option<Body<'_>>,
        headers: &[(&'static str, String)],
    ) -> Result<Reply, NetError> {
        self.while_active(self.client.unsigned(method, path, body, headers))
            .await
    }

    /// Delete an unfinished upload using only its stored upload capability.
    /// Cancelling a discarded draft must still work after host revocation.
    pub(crate) async fn cancel_host_upload(&self, path: &str) -> Result<Reply, NetError> {
        self.client.unsigned(Method::DELETE, path, None, &[]).await
    }

    pub(crate) fn subject_key(&self) -> [u8; 32] {
        self.device.verifying_key().to_bytes()
    }

    pub(crate) fn open_history(
        &self,
        pointer: &crate::content::HistoryPointer,
    ) -> Option<crate::blob::BlobRef> {
        if self.device_id.lock().ok()?.as_deref()? != pointer.device {
            return None;
        }
        pointer.open(&pointer.device, &self.device)
    }

    pub fn set_device_id(&self, id: &str) {
        if let Ok(mut held) = self.device_id.lock() {
            *held = Some(id.to_owned());
        }
    }

    /// A request signed as the device the cell knows, with `keyid` its id.
    pub async fn signed(
        &self,
        method: Method,
        path: &str,
        body: Option<Body<'_>>,
        headers: &[(&'static str, String)],
    ) -> Result<Reply, Failure> {
        let id = self.device_id().ok_or(Failure::State)?;
        self.signed_for(&id, method, path, body, headers).await
    }

    /// Bind a prepared mutation to the signing generation it journaled.
    pub(crate) async fn signed_for(
        &self,
        id: &str,
        method: Method,
        path: &str,
        body: Option<Body<'_>>,
        headers: &[(&'static str, String)],
    ) -> Result<Reply, Failure> {
        if self.access_lost() {
            return Err(NetError::AccessPaused.into());
        }
        let signer = Signer {
            key: &self.device,
            keyid: id,
        };
        Ok(self
            .while_active(self.client.signed(&signer, method, path, body, headers))
            .await?)
    }

    /// The mailbox, read as it arrives.
    pub async fn stream(&self, path: &str) -> Result<reqwest::Response, Failure> {
        self.signed_get(path, &[]).await
    }

    /// Signs as a key the cell does not know yet, naming the key itself
    /// (K1: a registration).
    pub fn registration_signer(&self) -> Signer<'_> {
        Signer {
            key: &self.device,
            keyid: &self.device_key,
        }
    }
}

pub(crate) struct AgentSelf {
    pub id: String,
    pub key: [u8; 32],
    pub sponsor: [u8; 32],
    pub card: AgentCard,
    /// The engagement rooms' remembered states, by MLS id: a room outside
    /// the card is in scope only when its grant admits this agent (A8).
    pub engagements: BTreeMap<Vec<u8>, EngagementState>,
}

impl AgentSelf {
    /// Whether this agent belongs in the room `mls_id`, by its card or by
    /// the room's grant (agents/scope.rs). Not for the sponsor room.
    pub(crate) fn admits(&self, mls_id: &[u8]) -> Admit {
        admits_remembered(&self.card, self.engagements.get(mls_id), mls_id)
    }

    fn room_roles(&self, chat: &Chat) -> Option<Admit> {
        if chat.internal
            || chat.state != ChatState::Active
            || chat.group_id.is_none()
            || self.card.expires_at <= crate::clock::unix_seconds()
        {
            return None;
        }
        if chat.kind == crate::outcome::ChatKind::Agent {
            return (chat.peer_identity.as_deref() == Some(self.sponsor.as_slice()))
                .then_some(Admit::Card);
        }
        Some(self.admits(&chat.mls_group_id)).filter(|admit| *admit != Admit::No)
    }

    pub(crate) fn can_list(&self, chat: &Chat) -> bool {
        self.room_roles(chat).is_some()
    }

    pub(crate) fn can_read(&self, chat: &Chat) -> bool {
        self.card.allows(Role::Read)
            && self.room_roles(chat).is_some_and(|admit| match admit {
                Admit::Grant(grant) => grant.roles.contains(&Role::Read),
                Admit::Card | Admit::No => true,
            })
    }
}

pub struct Session {
    pub store: Store,
    pub mls: Mls,
    pub net: Arc<Net>,
    pub identity: [u8; 32],
    pub(crate) reach_key: Option<crate::reach_key::ReachKey>,
    pub(crate) request_key: Option<Zeroizing<[u8; 32]>>,
    pub(crate) agent: Option<AgentSelf>,
    pub(crate) maintenance: MaintenanceClock,
}

impl Session {
    /// The actor in MLS is the host's own leaf, never the sponsor account.
    pub(crate) fn me(&self) -> [u8; 32] {
        self.agent.as_ref().map_or(self.identity, |agent| agent.key)
    }

    pub(crate) fn reach_key(&self) -> Result<&crate::reach_key::ReachKey, Failure> {
        self.reach_key.as_ref().ok_or(Failure::Policy)
    }

    pub(crate) fn owns_active_net(&self, net: &Net) -> bool {
        std::ptr::eq(self.net.as_ref(), net) && !net.access_lost()
    }

    pub(crate) fn fresh(
        vault: &Vault,
        store: Store,
        home: CellAddr,
        maintenance: MaintenanceClock,
    ) -> Result<Self, Failure> {
        Ok(Self {
            store,
            mls: Mls::new(&vault.identity, &vault.device, Vec::new())?,
            net: Arc::new(Net::new(home, vault.device.clone(), None)?),
            identity: vault.identity.verifying_key().to_bytes(),
            reach_key: Some(crate::reach_key::ReachKey::new(vault.identity.as_bytes())),
            request_key: Some(Zeroizing::new(vault.identity.to_scalar_bytes())),
            agent: None,
            maintenance,
        })
    }

    pub fn account(&self) -> Result<account::Account, Failure> {
        account::get(self.store.conn())?.ok_or(Failure::State)
    }

    /// Writes what OpenMLS changed and `work`'s rows in one transaction. If
    /// it fails, OpenMLS goes back to what the store holds.
    pub fn save<T>(
        &mut self,
        work: impl FnOnce(&Transaction<'_>) -> Result<T, StoreError>,
    ) -> Result<T, Failure> {
        let changes = self.mls.changes()?;
        let result = self.store.tx(|tx| {
            crate::store::mls_rows::apply(tx, &changes.upserts, &changes.deletes)?;
            work(tx)
        });
        match result {
            Ok(value) => {
                self.mls.stored(changes);
                Ok(value)
            }
            Err(_) => {
                self.mls.rollback()?;
                Err(Failure::Store)
            }
        }
    }

    /// Drops whatever OpenMLS changed since the last save.
    pub fn discard(&self) {
        let _ = self.mls.rollback();
    }
}
