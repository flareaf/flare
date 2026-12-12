//! Recovery at the irreversible transition (roadmap decision 38;
//! docs/guidelines/app.md F3/F5 and envelopes.md E2).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::*;
use crate::outcome::{CreateKeys, EraseDevice};
use crate::secrets::{MemorySecrets, SecretStore};
use crate::vault::{ITEM, Vault};
use crate::{CellAddr, Settings};

const OWN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaa@localhost:1";
const OTHER: &str = "baaaaaaaaaaaaaaaaaaaaaaaaa@localhost:1";

fn core(dir: &std::path::Path, keys: Arc<dyn SecretStore>) -> Core {
    Core::new(
        Settings {
            data_dir: dir.to_path_buf(),
            cell: CellAddr {
                host: "localhost:1".into(),
                base: "http://127.0.0.1:1".into(),
            },
            server: "test.server".into(),
        },
        keys,
        Box::new(|_| ()),
    )
}

async fn mark(core: &Core, id: &str, confirmed: bool) {
    let vault = Vault::generate();
    let writer = core.try_writer().await.unwrap();
    core.write_vault(&vault, &writer).await.unwrap();
    let mut session = core.start_account(&vault, "Ann", &writer).unwrap();
    session
        .save(|tx| {
            account::set_device(tx, OWN)?;
            deletion::start(tx, unix_seconds(), id)?;
            deletion::mark_self_sent(tx, id)?;
            if confirmed {
                deletion::confirm(tx, id)?;
            }
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn a_marked_deletion_finishes_on_load() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("profile");
    let keys = Arc::new(MemorySecrets::default());
    let original = core(&profile, keys.clone());
    mark(&original, OWN, true).await;
    drop(original);
    let cache = profile.join("media");
    fs::create_dir(&cache).unwrap();
    fs::write(cache.join("unfinished.sealed.part"), b"ciphertext").unwrap();

    // Confirmation was committed before the interruption; the cell need
    // not be reachable for this restart to wipe the profile.
    let restarted = core(&profile, keys.clone());
    assert_eq!(restarted.account().await, AccountState::None);
    assert_eq!(fs::read_dir(&profile).unwrap().count(), 1);
    assert!(profile.join(crate::lock::FILE_NAME).is_file());
    assert_eq!(keys.get(ITEM).unwrap(), None);
}

#[tokio::test]
async fn a_marker_for_another_device_never_authorizes_wipe() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("profile");
    let keys = Arc::new(MemorySecrets::default());
    let original = core(&path, keys.clone());
    mark(&original, OTHER, false).await;
    drop(original);

    let restarted = core(&path, keys.clone());
    assert_eq!(
        restarted.delete_account().await,
        DeleteAccount::Failed { step: LAST }
    );
    assert_eq!(restarted.account().await, AccountState::Unavailable);
    assert_eq!(restarted.erase_device().await, EraseDevice::Failed);
    assert!(path.join("flare.db").is_file());
    assert!(keys.get(ITEM).unwrap().is_some());
}

#[derive(Default)]
struct DeleteLocked {
    keys: MemorySecrets,
    locked: AtomicBool,
}

impl SecretStore for DeleteLocked {
    fn get(&self, name: &str) -> Result<Option<Vec<u8>>, SecretError> {
        self.keys.get(name)
    }

    fn put(&self, name: &str, value: &[u8]) -> Result<(), SecretError> {
        self.keys.put(name, value)
    }

    fn delete(&self, name: &str) -> Result<(), SecretError> {
        if self.locked.load(Ordering::SeqCst) {
            return Err(SecretError::Locked);
        }
        self.keys.delete(name)
    }
}

#[tokio::test]
async fn restart_after_filesystem_wipe_preserves_the_locked_keychain_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("profile");
    let keys = Arc::new(DeleteLocked::default());
    keys.locked.store(true, Ordering::SeqCst);
    let original = core(&path, keys.clone());
    mark(&original, OWN, true).await;
    assert_eq!(
        original.delete_account().await,
        DeleteAccount::Failed {
            step: DeleteStep::Wipe
        }
    );
    let marker = WipeMarker::for_dir(&path);
    assert!(marker.exists().unwrap());
    assert_eq!(fs::read_dir(&path).unwrap().count(), 2);
    let old_key = keys.get(ITEM).unwrap().unwrap();
    drop(original);

    let restarted = core(&path, keys.clone());
    assert_eq!(restarted.account().await, AccountState::Locked);
    assert_eq!(restarted.create_keys("New").await, CreateKeys::Failed);
    assert_eq!(keys.get(ITEM).unwrap(), Some(old_key));
    assert_eq!(fs::read_dir(&path).unwrap().count(), 2);
    keys.locked.store(false, Ordering::SeqCst);
    assert_eq!(restarted.delete_account().await, DeleteAccount::Deleted);
    assert_eq!(restarted.account().await, AccountState::None);
    assert!(!marker.exists().unwrap());
    assert_eq!(fs::read_dir(&path).unwrap().count(), 1);
    assert_eq!(keys.get(ITEM).unwrap(), None);
}

#[tokio::test]
async fn a_crash_after_key_deletion_cannot_admit_a_new_account_early() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("profile");
    let keys = Arc::new(MemorySecrets::default());
    let original = core(&path, keys.clone());
    mark(&original, OWN, true).await;
    let marker = WipeMarker::for_dir(&path);
    let writer = original.try_writer().await.unwrap();
    marker.begin().unwrap();
    marker.remove_account_files(&writer).unwrap();
    keys.delete(ITEM).unwrap();
    drop(writer);
    drop(original);

    let restarted = core(&path, keys.clone());
    assert_eq!(
        restarted.use_server("").await,
        crate::outcome::UseServer::Failed
    );
    assert_eq!(restarted.create_keys("New").await, CreateKeys::Failed);
    assert!(marker.exists().unwrap());
    assert_eq!(restarted.account().await, AccountState::None);
    assert!(!marker.exists().unwrap());
    assert_eq!(restarted.create_keys("New").await, CreateKeys::Created);
}

#[cfg(unix)]
#[tokio::test]
async fn deletion_does_not_follow_a_replaced_profile_directory() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("profile");
    let other = dir.path().join("other");
    let keys = Arc::new(MemorySecrets::default());
    let original = core(&profile, keys.clone());
    mark(&original, OWN, true).await;
    drop(original);
    fs::rename(&profile, &other).unwrap();
    WipeMarker::for_dir(&other).begin().unwrap();
    std::os::unix::fs::symlink(&other, &profile).unwrap();

    let restarted = core(&profile, keys.clone());
    assert_eq!(restarted.account().await, AccountState::Unavailable);
    assert!(restarted.delete_account().await != DeleteAccount::Deleted);
    assert!(other.join("flare.db").is_file());
    assert!(keys.get(ITEM).unwrap().is_some());
}

#[tokio::test]
async fn local_erase_waits_for_the_writer_and_reclaims_both_media_trees() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("profile");
    let keys = Arc::new(MemorySecrets::default());
    let core = core(&path, keys.clone());
    assert_eq!(core.create_keys("Ann").await, CreateKeys::Created);
    let files = core.inner.erasure.media_files.read().await;
    let eraser = core.clone();
    let done = tokio::spawn(async move { eraser.erase_device().await });
    tokio::time::timeout(Duration::from_secs(5), core.inner.erasure.wait_paused())
        .await
        .unwrap();
    for file in [
        path.join("blobs/outgoing/send.sealed"),
        path.join("media/receive.sealed.part"),
        path.join("backup-spool/chunk-0.sealed"),
    ] {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, b"ciphertext from an older job").unwrap();
    }
    assert!(keys.get(ITEM).unwrap().is_some());
    drop(files);

    assert_eq!(done.await.unwrap(), EraseDevice::Done);
    assert!(!path.join("blobs/outgoing").exists());
    assert!(!path.join("media").exists());
    assert!(!path.join("backup-spool").exists());
    assert!(!path.join("flare.db").exists());
    assert_eq!(keys.get(ITEM).unwrap(), None);
}

#[tokio::test]
async fn a_spool_that_cannot_be_unlinked_keeps_the_account_open_and_fails_erase() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("profile");
    let keys = Arc::new(MemorySecrets::default());
    let original = core(&path, keys.clone());
    assert_eq!(original.create_keys("Ann").await, CreateKeys::Created);
    drop(original);
    let spool = path.join("backup-spool");
    fs::create_dir_all(&spool).unwrap();
    fs::write(spool.join("chunk-0.sealed"), b"ciphertext").unwrap();
    let mode = |mode| fs::set_permissions(&spool, fs::Permissions::from_mode(mode)).unwrap();
    mode(0o500);
    // Root unlinks regardless; the denial is then not observable here.
    let denied = fs::write(spool.join("probe"), b"").is_err();

    let restarted = core(&path, keys.clone());
    let state = restarted.account().await;
    let erased = restarted.erase_device().await;
    // As root the erase removed the spool; there is nothing to restore.
    if spool.exists() {
        mode(0o700);
    }
    assert!(
        matches!(state, AccountState::Unpublished { .. }),
        "{state:?}"
    );
    if denied {
        assert_eq!(erased, EraseDevice::Failed);
        assert!(spool.join("chunk-0.sealed").exists());
    } else {
        assert_eq!(erased, EraseDevice::Done);
    }
    assert!(!path.join("flare.db").exists());
    assert_eq!(keys.get(ITEM).unwrap(), None);
}

#[tokio::test]
async fn a_waiter_opened_before_wipe_still_excludes_a_new_opener() {
    use crate::lock::{LockFile, TryAcquire};

    let dir = tempfile::tempdir().unwrap();
    let core = core(dir.path(), Arc::new(MemorySecrets::default()));
    let writer = core.try_writer().await.unwrap();
    fs::write(dir.path().join("media-test"), b"ciphertext").unwrap();
    let waiter = LockFile::open(dir.path()).await.unwrap();
    let marker = WipeMarker::for_dir(dir.path());
    marker.begin().unwrap();
    marker.remove_account_files(&writer).unwrap();
    marker.finish().unwrap();
    drop(writer);
    let Ok(_waiter) = waiter.try_acquire() else {
        panic!("existing descriptor cannot take the profile");
    };
    let newcomer = LockFile::open(dir.path()).await.unwrap();
    assert!(matches!(newcomer.try_acquire(), Err(TryAcquire::Busy(_))));
}
