//! `Core`: the one object a host holds. It loads the account from the
//! keychain and the encrypted store when first asked, tells the host what
//! changed through a listener, and keeps the mailbox and the outbox moving
//! in `run` (ARCHITECTURE.md C1, C3; docs/guidelines/app.md F2, F3).

mod admission;
mod load;
mod notify;
mod writer;

pub(crate) use admission::{AdmissionStep, OwnAdmission};
pub(crate) use writer::LoadDeadline;
pub use writer::{ExclusiveError, ExclusiveWriter};

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::{Mutex, Notify, watch};
use tokio::time::Instant;
use zeroize::Zeroizing;

use crate::account_erase::Erasure;
use crate::cell::CellCache;
use crate::clock::{MaintenanceClock, RetryClock};
use crate::contacts::ReachRetry;
use crate::link::{Approving, Joining};
use crate::lock::WriterLock;
use crate::net::CellAddr;
use crate::outcome::{Connection, ConnectionState, Event};
use crate::secrets::{SecretError, SecretStore};
use crate::session::Session;
use crate::signup::Choice;
use crate::vault::{Decoded, ITEM, Vault};

/// Where the account lives on this device and which cell it signs up on.
#[derive(Clone, Debug)]
pub struct Settings {
    pub data_dir: PathBuf,
    pub cell: CellAddr,
    /// The name people know the server by (`flareaf.com`), shown until the
    /// cell names it.
    pub server: String,
}

pub type Listener = Box<dyn Fn(Event) + Send + Sync>;

#[derive(Clone)]
pub struct Core {
    pub(crate) inner: Arc<Inner>,
}

pub(crate) struct Inner {
    pub settings: Settings,
    pub secrets: Arc<dyn SecretStore>,
    vault_read_only: bool,
    pub session: Mutex<Option<Session>>,
    pub erasure: Erasure,
    pub lifecycle: watch::Sender<bool>,
    pub calls: crate::calls::Calls,
    #[cfg(any(test, feature = "test-clock"))]
    pub turn_clock: Option<MaintenanceClock>,
    #[cfg(any(test, feature = "test-clock"))]
    pub pin_seams: crate::messages::references::Seams,
    pub mailbox_turn: Mutex<()>,
    pub notifier: std::sync::Mutex<Option<crate::notify::SharedNotifier>>,
    pub call_queue: crate::notify::CallQueue,
    exclusive_writer: Option<WriterLock>,
    pub signup_choice: std::sync::Mutex<Option<Choice>>,
    pub publication: Mutex<Option<Instant>>,
    pub invite_turn: Mutex<()>,
    pub joining: Joining,
    pub approving: Approving,
    pub pairings: crate::agents::Pairings,
    pub host_pairing: Mutex<Option<crate::agent_account::Pending>>,
    pub agents_wake: Notify,
    pub maintenance: MaintenanceClock,
    pub maintenance_wake: Notify,
    pub history_wake: Notify,
    pub expiry_wake: Notify,
    pub media_wake: Notify,
    pub cache_wake: Notify,
    pub photo_wake: Notify,
    pub cache_settled: Notify,
    pub intakes: crate::media::intake::Intakes,
    pub history_turn: Mutex<()>,
    pub device_change: Arc<Mutex<()>>,
    pub access_probe: Mutex<Option<Instant>>,
    #[cfg(test)]
    test_cells: [Option<CellAddr>; 2],
    listener: Listener,
    connection: std::sync::Mutex<ConnectionState>,
    pub cell: std::sync::Mutex<CellCache>,
    pub cell_refresh: Mutex<()>,
    pub key_log_turn: Mutex<()>,
    pub key_log_wake: Notify,
    /// Rung when there is something to send or the account became ready.
    pub wake: Notify,
    /// A send and its settlement are one outbox turn, even during invite acceptance.
    pub flush_lock: Mutex<()>,
    pub host_settled: Notify,
    pub host_files_wake: Notify,
    /// One contact-token turn, including its durable intent and cell reply.
    pub reach_lock: Mutex<ReachRetry>,
    pub reach_wake: Notify,
    pub keys_wake: Notify,
    pub own_lock: Mutex<()>,
    pub own_wake: Notify,
    pub own_admission: Mutex<OwnAdmission>,
    pub own_admission_dirty: AtomicBool,
    pub legacy_wake: Notify,
    pub retry_clock: RetryClock,
    pub tree_inline_max: usize,
    /// The private build's preview requests and snapshots, which die with
    /// the session that made them (docs/guidelines/release.md R9).
    #[cfg(feature = "private-link-previews")]
    pub previews: crate::previews::Previews,
    /// Verified-prefix playback's running jobs and its one lease, which
    /// die with this Core (docs/guidelines/app.md F8).
    #[cfg(feature = "progressive-video")]
    pub playback: crate::media::progressive::Leases,
}

/// What loading found.
pub(crate) enum Loaded {
    Ready,
    None,
    Locked,
    Unavailable,
}

impl Core {
    pub fn new(settings: Settings, secrets: Arc<dyn SecretStore>, listener: Listener) -> Core {
        Self::new_with_writer(settings, secrets, listener, None, false)
    }

    /// This isolated drain borrows a native keychain snapshot and cannot
    /// persist an upgrade. It only uses the legacy device credentials.
    pub(crate) fn new_headless(settings: Settings, secrets: Arc<dyn SecretStore>) -> Self {
        Self::new_with_writer(settings, secrets, Box::new(|_| {}), None, true)
    }

    fn new_with_writer(
        settings: Settings,
        secrets: Arc<dyn SecretStore>,
        listener: Listener,
        exclusive_writer: Option<WriterLock>,
        vault_read_only: bool,
    ) -> Self {
        let cell = CellCache::load(
            &settings.data_dir,
            settings.cell.clone(),
            settings.server.clone(),
        );
        let signup_choice = Choice::load(&settings);
        let tree_inline_max = crate::mls::tree_blob::inline_max(&settings.data_dir);
        Core {
            inner: Arc::new(Inner {
                settings,
                secrets,
                vault_read_only,
                session: Mutex::new(None),
                erasure: Erasure::default(),
                lifecycle: watch::Sender::new(false),
                calls: crate::calls::Calls::default(),
                #[cfg(any(test, feature = "test-clock"))]
                turn_clock: None,
                #[cfg(any(test, feature = "test-clock"))]
                pin_seams: Default::default(),
                mailbox_turn: Mutex::new(()),
                notifier: std::sync::Mutex::new(None),
                call_queue: crate::notify::CallQueue::default(),
                exclusive_writer,
                signup_choice: std::sync::Mutex::new(signup_choice),
                publication: Mutex::new(None),
                invite_turn: Mutex::new(()),
                joining: Joining::default(),
                approving: Approving::default(),
                pairings: crate::agents::Pairings::default(),
                host_pairing: Mutex::new(None),
                agents_wake: Notify::new(),
                maintenance: MaintenanceClock::default(),
                maintenance_wake: Notify::new(),
                history_wake: Notify::new(),
                expiry_wake: Notify::new(),
                media_wake: Notify::new(),
                cache_wake: Notify::new(),
                photo_wake: Notify::new(),
                cache_settled: Notify::new(),
                intakes: crate::media::intake::Intakes::default(),
                history_turn: Mutex::new(()),
                device_change: Arc::new(Mutex::new(())),
                access_probe: Mutex::new(None),
                #[cfg(test)]
                test_cells: [None, None],
                listener,
                connection: std::sync::Mutex::new(ConnectionState::Offline),
                cell: std::sync::Mutex::new(cell),
                cell_refresh: Mutex::new(()),
                key_log_turn: Mutex::new(()),
                key_log_wake: Notify::new(),
                wake: Notify::new(),
                flush_lock: Mutex::new(()),
                host_settled: Notify::new(),
                host_files_wake: Notify::new(),
                reach_lock: Mutex::new(ReachRetry::default()),
                reach_wake: Notify::new(),
                keys_wake: Notify::new(),
                own_lock: Mutex::new(()),
                own_wake: Notify::new(),
                own_admission: Mutex::default(),
                own_admission_dirty: AtomicBool::new(false),
                legacy_wake: Notify::new(),
                retry_clock: RetryClock::new(),
                tree_inline_max,
                #[cfg(feature = "private-link-previews")]
                previews: Default::default(),
                #[cfg(feature = "progressive-video")]
                playback: Default::default(),
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_cells(mut self, ports: [u16; 2]) -> Option<Self> {
        Arc::get_mut(&mut self.inner)?.test_cells = ports.map(|port| {
            Some(CellAddr {
                host: format!("localhost:{port}"),
                base: format!("http://127.0.0.1:{port}"),
            })
        });
        Some(self)
    }

    /// Set the fixture-owned clock before sharing this Core with a runner.
    #[cfg(any(test, feature = "test-clock"))]
    pub fn with_test_clock(mut self, clock: crate::TestClock) -> Option<Self> {
        Arc::get_mut(&mut self.inner)?.maintenance = MaintenanceClock::with_test(clock);
        Some(self)
    }

    /// A newly bound chat may sort before the admission sweep's cursor.
    pub(crate) fn wake_own_admission_for_chat(&self) {
        self.inner
            .own_admission_dirty
            .store(true, Ordering::Release);
        self.inner.own_wake.notify_one();
    }

    pub(crate) fn db_path(&self) -> PathBuf {
        self.inner.settings.data_dir.join("flare.db")
    }

    pub fn connection(&self) -> Connection {
        let state = match self.inner.connection.lock() {
            Ok(held) => *held,
            Err(_) => ConnectionState::Offline,
        };
        Connection { state }
    }

    pub(crate) async fn read_vault(&self) -> Result<Option<Vault>, SecretError> {
        Ok(self.read_vault_record().await?.map(Decoded::into_vault))
    }

    pub(crate) async fn read_vault_record(&self) -> Result<Option<Decoded>, SecretError> {
        let secrets = Arc::clone(&self.inner.secrets);
        tokio::task::spawn_blocking(move || match secrets.get(ITEM)?.map(Zeroizing::new) {
            None => Ok(None),
            Some(bytes) => Vault::decode(&bytes)
                .map(Some)
                .ok_or(SecretError::Unavailable),
        })
        .await
        .map_err(|_| SecretError::Unavailable)?
    }

    pub(crate) async fn write_vault(
        &self,
        vault: &Vault,
        writer: &WriterLock,
    ) -> Result<(), SecretError> {
        self.write_vault_bytes(vault.encode(), writer).await
    }

    async fn write_vault_bytes(
        &self,
        bytes: Zeroizing<Vec<u8>>,
        writer: &WriterLock,
    ) -> Result<(), SecretError> {
        let secrets = Arc::clone(&self.inner.secrets);
        let writer = writer.clone();
        tokio::task::spawn_blocking(move || {
            let _writer = writer;
            secrets.put(ITEM, &bytes)
        })
        .await
        .map_err(|_| SecretError::Unavailable)?
    }

    /// Runs `work` on the loaded account under the session lock.
    pub(crate) async fn with_session<T>(
        &self,
        work: impl FnOnce(&mut Session) -> Result<T, crate::session::Failure>,
    ) -> Result<T, crate::session::Failure> {
        let (mut guard, loaded) = self.session().await;
        let (Loaded::Ready, Some(session)) = (loaded, guard.as_mut()) else {
            return Err(crate::session::Failure::State);
        };
        work(session)
    }

    /// How to reach the cell `host`: the configured address when it is that
    /// cell, else `https://<host>`.
    pub(crate) fn cell_for(&self, host: &str) -> CellAddr {
        self.configured_cell(host)
            .unwrap_or_else(|| CellAddr::https(host))
    }

    fn configured_cell(&self, host: &str) -> Option<CellAddr> {
        if self.inner.settings.cell.host == host {
            return Some(self.inner.settings.cell.clone());
        }
        #[cfg(test)]
        if let Some(address) = self
            .inner
            .test_cells
            .iter()
            .flatten()
            .find(|address| address.host == host)
        {
            return Some(address.clone());
        }
        None
    }
}
