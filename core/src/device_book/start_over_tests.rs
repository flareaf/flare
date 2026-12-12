//! Start over against a publish in flight (docs/guidelines/app.md F3).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::time::Duration;

use crate::outcome::{AccountState, CreateKeys, StartOver};
use crate::secrets::{MemorySecrets, SecretStore};
use crate::store::account;
use crate::vault::ITEM;
use crate::{CellAddr, Core, Settings};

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

#[tokio::test]
async fn a_publish_that_finishes_first_keeps_the_account() {
    let dir = tempfile::tempdir().unwrap();
    let keys = Arc::new(MemorySecrets::default());
    let core = core(dir.path(), keys.clone());
    assert_eq!(core.create_keys("Ann").await, CreateKeys::Created);
    #[cfg(feature = "private-link-previews")]
    let epoch = core.inner.previews.epoch();
    // A publish in flight holds the lock; Start over queues behind it.
    let publishing = core.inner.publication.lock().await;
    let eraser = core.clone();
    let erase = tokio::spawn(async move { eraser.start_over().await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!erase.is_finished());
    {
        let (mut guard, _) = core.session().await;
        let session = guard.as_mut().unwrap();
        session
            .save(|tx| account::set_device(tx, "aaaaaaaaaaaaaaaaaaaaaaaaaa@localhost:1"))
            .unwrap();
    }
    drop(publishing);

    assert_eq!(erase.await.unwrap(), StartOver::Published);
    assert_eq!(core.keys_forgotten(), 0);
    // A refused Start over cancels no preview.
    #[cfg(feature = "private-link-previews")]
    assert_eq!(core.inner.previews.epoch(), epoch);
    assert!(keys.get(ITEM).unwrap().is_some());
    assert!(dir.path().join("flare.db").exists());
}

#[tokio::test]
async fn an_unconfirmed_account_is_erased() {
    let dir = tempfile::tempdir().unwrap();
    let keys = Arc::new(MemorySecrets::default());
    let core = core(dir.path(), keys.clone());
    assert_eq!(core.create_keys("Ann").await, CreateKeys::Created);

    assert_eq!(core.keys_forgotten(), 0);
    assert_eq!(core.start_over().await, StartOver::Done);
    // The host fences what it held by this, even after a failed cleanup.
    assert_eq!(core.keys_forgotten(), 1);
    assert_eq!(keys.get(ITEM).unwrap(), None);
    assert_eq!(core.account().await, AccountState::None);
}
