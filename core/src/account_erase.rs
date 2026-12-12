//! Quiesce local writers before wiping an installation (roadmap decision 38;
//! docs/guidelines/envelopes.md E2/E3 and app.md F3).

use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use tokio::sync::{RwLock, watch};

use crate::Core;
use crate::engine::Loaded;
use crate::lock::{FILE_NAME, WriterLock};
use crate::outcome::{ConnectionState, Event};
use crate::secrets::SecretError;
use crate::vault::ITEM;

pub(crate) struct Erasure {
    pending: AtomicBool,
    /// Moves on each time an account key is deleted: the irreversible step
    /// of an erase or delete, whatever its later cleanup answers.
    keys_forgotten: AtomicU64,
    pub media_files: Arc<RwLock<()>>,
    paused: watch::Sender<bool>,
}

impl Default for Erasure {
    fn default() -> Self {
        Self {
            pending: AtomicBool::new(false),
            keys_forgotten: AtomicU64::new(0),
            media_files: Arc::new(RwLock::new(())),
            paused: watch::channel(false).0,
        }
    }
}

pub(crate) struct Pause<'a>(&'a watch::Sender<bool>);

impl Drop for Pause<'_> {
    fn drop(&mut self) {
        self.0.send_replace(false);
    }
}

impl Erasure {
    pub fn pending(&self) -> bool {
        self.pending.load(Ordering::Acquire)
    }

    pub fn set_pending(&self, pending: bool) {
        self.pending.store(pending, Ordering::Release);
    }

    pub fn pause(&self) -> Pause<'_> {
        self.paused.send_replace(true);
        Pause(&self.paused)
    }

    pub fn paused(&self) -> bool {
        *self.paused.borrow()
    }

    pub async fn wait_paused(&self) {
        let _ = self.paused.subscribe().wait_for(|paused| *paused).await;
    }
}

impl Core {
    pub(crate) fn reload_wipe_marker(&self, _writer: &WriterLock) -> Option<Loaded> {
        // A different process may have completed the wipe before this one
        // got the writer. Refresh the marker before touching the store.
        self.inner.erasure.set_pending(false);
        self.load_wipe_marker()
    }

    pub(crate) fn load_wipe_marker(&self) -> Option<Loaded> {
        let erasure = &self.inner.erasure;
        if erasure.pending() {
            return Some(Loaded::Unavailable);
        }
        match WipeMarker::for_dir(&self.inner.settings.data_dir).exists() {
            Ok(false) => None,
            Ok(true) => {
                erasure.set_pending(true);
                Some(Loaded::Unavailable)
            }
            Err(_) => Some(Loaded::Unavailable),
        }
    }

    pub(crate) async fn run_media_workers(&self) {
        let erasure = &self.inner.erasure;
        let mut pause = erasure.paused.subscribe();
        loop {
            if pause.wait_for(|paused| !*paused).await.is_err() {
                return;
            }
            let _files = erasure.media_files.read().await;
            if !erasure.paused() {
                tokio::join!(self.run_media(), self.run_media_downloads());
            }
        }
    }

    pub(crate) async fn forget_account_keys(&self) -> Result<(), SecretError> {
        let secrets = Arc::clone(&self.inner.secrets);
        tokio::task::spawn_blocking(move || secrets.delete(ITEM))
            .await
            .map_err(|_| SecretError::Unavailable)??;
        self.inner
            .erasure
            .keys_forgotten
            .fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    /// How many times this process deleted an account key. A host compares
    /// it across an erase that answered `Failed`: when it moved, the account
    /// is gone and whatever the host held for it must go too.
    pub fn keys_forgotten(&self) -> u64 {
        self.inner.erasure.keys_forgotten.load(Ordering::SeqCst)
    }

    pub(crate) async fn account_erased(&self) {
        if let Some(event) = self.invalidate_call() {
            self.emit(event);
        }
        self.inner.pairings.reset().await;
        let cell = self.signup_cell();
        self.bind_cell(&cell, Some(&self.signup_name_for(&cell.host)));
        self.set_connection(ConnectionState::Offline);
        self.emit(Event::DevicesChanged);
        self.emit(Event::AgentsChanged);
        self.emit(Event::ChatsChanged);
        self.inner.cache_settled.notify_waiters();
    }

    /// Local-device erase leaves host configuration in place but reclaims
    /// both trees of account-owned media ciphertext.
    pub(crate) fn remove_media_files(&self) -> io::Result<()> {
        let outgoing = self.media_staging();
        let parent = outgoing.parent().ok_or(ErrorKind::InvalidInput)?;
        match fs::symlink_metadata(parent) {
            Ok(meta) if meta.is_dir() => remove_tree(&outgoing)?,
            Ok(_) => return Err(ErrorKind::NotADirectory.into()),
            Err(error) if error.kind() == ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
        remove_tree(&self.media_cache_dir())
    }
}

/// A 1.0.x client killed mid-snapshot could leave its encrypted backup
/// spool behind; nothing writes it any more. Every store open tries this
/// and moves on; erase fails without it. Call under the writer lock.
pub(crate) fn remove_legacy_backup_spool(profile: &Path) -> io::Result<()> {
    remove_tree(&profile.join("backup-spool"))
}

fn remove_tree(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(dir),
        Ok(_) => fs::remove_file(dir),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// An empty, nonsecret handoff inside this profile. The encrypted journal
/// is authoritative until the cell confirms removal. Only then may this
/// marker outlive the database and let a restart finish keychain deletion.
/// Keep it inside the profile: the OS need not permit sibling app data.
pub(crate) struct WipeMarker<'a>(&'a Path);

const WIPE_MARKER: &str = "account-deletion.wipe";

impl<'a> WipeMarker<'a> {
    pub(crate) fn for_dir(dir: &'a Path) -> Self {
        Self(dir)
    }

    pub(crate) fn exists(&self) -> io::Result<bool> {
        match fs::symlink_metadata(self.0) {
            Ok(meta) if meta.is_dir() => (),
            Ok(_) => return Err(ErrorKind::NotADirectory.into()),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        }
        match fs::symlink_metadata(self.0.join(WIPE_MARKER)) {
            Ok(meta) if meta.is_file() && meta.len() == 0 => Ok(true),
            Ok(_) => Err(ErrorKind::InvalidData.into()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn begin(&self) -> io::Result<()> {
        if !self.exists()? {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(self.0.join(WIPE_MARKER))?
                .sync_all()?;
        }
        self.sync_profile()
    }

    pub(crate) fn remove_account_files(&self, _writer: &WriterLock) -> io::Result<()> {
        if !self.exists()? {
            return Err(ErrorKind::NotFound.into());
        }
        for entry in fs::read_dir(self.0)? {
            let entry = entry?;
            let name = entry.file_name();
            // A previously opened waiter is still attached to this inode.
            if name != WIPE_MARKER && name != FILE_NAME {
                remove_tree(&entry.path())?;
            }
        }
        self.sync_profile()
    }

    pub(crate) fn finish(&self) -> io::Result<()> {
        fs::remove_file(self.0.join(WIPE_MARKER))?;
        if let Err(error) = self.sync_profile() {
            // Do not unblock creation if this unlink was not durable.
            self.begin()?;
            return Err(error);
        }
        Ok(())
    }

    fn sync_profile(&self) -> io::Result<()> {
        #[cfg(unix)]
        fs::File::open(self.0)?.sync_all()?;
        Ok(())
    }
}
