//! Wakes (docs/guidelines/push.md P1 to P6; ARCHITECTURE.md §5, §7): the
//! only code that talks to a push provider. `wake` takes a mailbox id and
//! nothing else, so nothing about a message, its group, its size or the
//! number waiting can reach a payload (P1, P2); each provider's payload
//! and collapse key are constants of its file. A dead target is deleted
//! if it is still the one the wake used (P3); only the cell's own faults
//! mark APNs or FCM failing, each its own flag (P5). A target is never
//! logged, never in an answer and never sent to another cell (P4): a
//! failed wake logs `code` and `status` alone.

pub mod apns;
pub mod fcm;
pub mod unifiedpush;

use std::collections::HashSet;
use std::fs;
use std::io;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::Semaphore;
use tracing::Instrument;
use zeroize::Zeroizing;

use crate::config::PushConfig;
use crate::state::{AppState, StartError};
use crate::store::push::{Claim, Provider, PushTarget};

/// The seconds after a wake in which a device is not woken again.
const WINDOW_SECS: u64 = 30;

/// What one wake did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wake {
    Sent,
    /// A followed stream of the mailbox will be told: no wake.
    StreamOpen,
    NoTarget,
    /// Woken inside the window: one wake is sent at its end.
    Deferred,
    /// The provider reported the target dead, and it was deleted (P3).
    TargetGone,
    Failed,
}

/// Why a provider did not take a wake. A status is 0 when none came back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
    /// The target is gone for good (P3).
    Dead,
    /// The cell's own fault: no answer, 5xx, 429, or its credentials
    /// refused. The provider is failing (P5).
    Fault(u16),
    /// Anything else: this wake was not taken, and the provider is not
    /// failing for it.
    Refused(u16),
}

/// The cell's one sender of wakes, built in `AppState::open`.
pub struct Pusher {
    http: reqwest::Client,
    config: PushConfig,
    apns: Option<apns::Apns>,
    fcm: Option<fcm::Fcm>,
    /// APNs's, then FCM's: whether its last answer was the cell's fault.
    failing: [AtomicBool; 2],
    /// The UnifiedPush lookups that may run at once (P6).
    lookups: Arc<Semaphore>,
    window: AtomicU64,
    deferred: Mutex<HashSet<i64>>,
}

impl Pusher {
    /// Reads and checks the APNs key and the FCM service account: each its
    /// owner's alone, and parsed. An error names the setting, never what
    /// the file holds.
    pub fn open(config: &PushConfig, http: reqwest::Client) -> Result<Pusher, StartError> {
        let apns = match &config.apns {
            Some(settings) => {
                let pem = read_private(&settings.key, "FLARE_APNS_KEY")?;
                Some(apns::Apns::new(settings, &pem)?)
            }
            None => None,
        };
        let fcm = match &config.fcm {
            Some(settings) => {
                let name = "FLARE_FCM_SERVICE_ACCOUNT";
                let json = read_private(&settings.service_account, name)?;
                Some(fcm::Fcm::new(&json)?)
            }
            None => None,
        };
        if config.insecure_targets {
            tracing::warn!("FLARE_PUSH_INSECURE_TARGETS=1: UnifiedPush targets are not checked");
        }
        Ok(Pusher {
            http,
            config: config.clone(),
            apns,
            fcm,
            failing: [AtomicBool::new(false), AtomicBool::new(false)],
            lookups: Arc::new(Semaphore::new(unifiedpush::LOOKUPS)),
            window: AtomicU64::new(WINDOW_SECS),
            deferred: Mutex::new(HashSet::new()),
        })
    }

    /// Whether the last answer of APNs, or of FCM, was the cell's own
    /// fault: the monitor's `push` (docs/guidelines/observability.md O5).
    pub fn failing(&self) -> bool {
        self.failing.iter().any(|flag| flag.load(Ordering::Relaxed))
    }

    /// Sets the window, in seconds. For tests.
    pub fn set_window(&self, secs: u64) {
        self.window.store(secs, Ordering::Relaxed);
    }

    /// The permits UnifiedPush lookups take. For tests.
    pub fn lookups(&self) -> &Arc<Semaphore> {
        &self.lookups
    }

    /// Whether a wake of `mailbox_id` waits for the window's end. For
    /// tests.
    pub fn is_deferred(&self, mailbox_id: i64) -> bool {
        self.deferred().contains(&mailbox_id)
    }

    /// Whether a device may register with `provider` here: UnifiedPush
    /// always, APNs and FCM when their settings are given.
    pub fn offers(&self, provider: Provider) -> bool {
        match provider {
            Provider::Apns => self.apns.is_some(),
            Provider::Fcm => self.fcm.is_some(),
            Provider::UnifiedPush => true,
        }
    }

    /// Where a wake to the UnifiedPush `target` would go, by this cell's
    /// rule (P6).
    pub async fn check_target(&self, target: &str) -> Result<SocketAddr, unifiedpush::TargetError> {
        let insecure = self.config.insecure_targets;
        unifiedpush::check_target(target, insecure, &self.lookups).await
    }

    /// Wakes the device of `mailbox_id`, if it should be: no open stream,
    /// no deferred wake pending, a target, and no wake in the window. A
    /// wake inside the window is deferred to its end, once. The target is
    /// read before the claim writes, so a device that is not woken costs
    /// no write.
    pub async fn wake(&self, app: &AppState, mailbox_id: i64) -> Wake {
        if app.streams.is_open(&mailbox_id) {
            return Wake::StreamOpen;
        }
        if self.deferred().contains(&mailbox_id) {
            return Wake::Deferred;
        }
        let window = i64::try_from(self.window.load(Ordering::Relaxed)).unwrap_or(i64::MAX);
        let now = app.clock.unix();
        match app.store.push_target(mailbox_id).await {
            Ok(None) => return Wake::NoTarget,
            Ok(Some((_, Some(last)))) if last > now.saturating_sub(window) => {
                self.defer(app, mailbox_id, last.saturating_add(window) - now);
                return Wake::Deferred;
            }
            Ok(Some(_)) => {}
            Err(error) => {
                tracing::error!(%error, "push storage");
                return Wake::Failed;
            }
        }
        match app.store.push_claim_wake(mailbox_id, now, window).await {
            Ok(Claim::Send(target)) => self.send(app, target).await,
            Ok(Claim::Debounced { wait, .. }) => {
                self.defer(app, mailbox_id, wait);
                Wake::Deferred
            }
            Ok(Claim::NoTarget) => Wake::NoTarget,
            Err(error) => {
                tracing::error!(%error, "push storage");
                Wake::Failed
            }
        }
    }

    fn deferred(&self) -> std::sync::MutexGuard<'_, HashSet<i64>> {
        self.deferred.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// One wake at the end of the window, unless one is pending already.
    /// It waits `wait` seconds, never more than the window: a clock that
    /// stepped back leaves a last wake in the future. It is sent only if
    /// the server is not stopping, no stream is open and the mailbox still
    /// holds something.
    fn defer(&self, app: &AppState, mailbox_id: i64, wait: i64) {
        // Checked and inserted under one lock: one task per mailbox.
        if !self.deferred().insert(mailbox_id) {
            return;
        }
        let app = app.clone();
        let window = self.window.load(Ordering::Relaxed);
        let wait = Duration::from_secs(u64::try_from(wait).unwrap_or(0).min(window));
        let deferred = async move {
            let slept = tokio::select! {
                () = tokio::time::sleep(wait) => true,
                () = app.closing.begun() => false,
            };
            // Removed before deciding, so an arrival from now on defers anew.
            app.push.deferred().remove(&mailbox_id);
            if !slept || app.closing.is_begun() || app.streams.is_open(&mailbox_id) {
                return;
            }
            // A mailbox that is gone, or drained meanwhile, is nothing to wake.
            if !app
                .store
                .held(mailbox_id)
                .await
                .is_ok_and(|held| held.oldest.is_some())
            {
                return;
            }
            let Ok(Some((device_id, _))) = app.store.push_target(mailbox_id).await else {
                return;
            };
            let forced = app.store.push_force_wake(device_id, app.clock.unix());
            if let Ok(Some(target)) = forced.await {
                app.push.send(&app, target).await;
            }
        };
        tokio::spawn(deferred.in_current_span());
    }

    /// Sends one wake to `target`, deletes it when it is dead and still
    /// the device's, and keeps whether APNs or FCM is failing.
    async fn send(&self, app: &AppState, target: PushTarget) -> Wake {
        let now = app.clock.unix();
        let (code, sent) = match target.provider {
            Provider::Apns => {
                let sent = match &self.apns {
                    Some(apns) => Some(
                        apns.send(&self.http, &self.config, &target.target, now)
                            .await,
                    ),
                    None => None,
                };
                ("push_apns", sent)
            }
            Provider::Fcm => {
                let sent = match &self.fcm {
                    Some(fcm) => Some(
                        fcm.send(&self.http, &self.config, &target.target, now)
                            .await,
                    ),
                    None => None,
                };
                ("push_fcm", sent)
            }
            Provider::UnifiedPush => {
                let insecure = self.config.insecure_targets;
                let sent = unifiedpush::send(&target.target, insecure, &self.lookups).await;
                ("push_unifiedpush", Some(sent))
            }
        };
        // UnifiedPush's distributor is the person's choice, not the cell's.
        let flag = match target.provider {
            Provider::Apns => Some(&self.failing[0]),
            Provider::Fcm => Some(&self.failing[1]),
            Provider::UnifiedPush => None,
        };
        let mark = |failing: bool| {
            if let Some(flag) = flag {
                flag.store(failing, Ordering::Relaxed);
            }
        };
        let Some(sent) = sent else {
            // Registered while the provider was set up, and it is not now.
            tracing::warn!(code, status = 0u16, "wake failed");
            return Wake::Failed;
        };
        match sent {
            Ok(()) => {
                mark(false);
                Wake::Sent
            }
            Err(SendError::Dead) => {
                mark(false);
                let PushTarget {
                    device_id, target, ..
                } = target;
                if let Err(error) = app.store.push_delete_if(device_id, target).await {
                    tracing::error!(%error, "push storage");
                }
                Wake::TargetGone
            }
            Err(SendError::Fault(status)) => {
                mark(true);
                tracing::warn!(code, status, "wake failed");
                Wake::Failed
            }
            Err(SendError::Refused(status)) => {
                tracing::warn!(code, status, "wake refused");
                Wake::Failed
            }
        }
    }
}

/// A provider's key file, refused when anyone but its owner can read it,
/// as the cell key is (`cell_key::read_seed`). The error names `setting`.
fn read_private(path: &Path, setting: &str) -> io::Result<Zeroizing<Vec<u8>>> {
    let named = |error: io::Error| io::Error::new(error.kind(), format!("{setting}: {error}"));
    let bytes = Zeroizing::new(fs::read(path).map_err(named)?);
    if fs::metadata(path).map_err(named)?.permissions().mode() & 0o077 != 0 {
        let reason = format!("{setting}: the key file must be its owner's alone (chmod 600)");
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, reason));
    }
    Ok(bytes)
}

/// A key file that does not parse. Names the setting alone.
fn unreadable(setting: &str) -> io::Error {
    let reason = format!("{setting}: the key file could not be parsed");
    io::Error::new(io::ErrorKind::InvalidData, reason)
}
