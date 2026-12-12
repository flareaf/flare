//! A saved file appears under its name only when the request still wants
//! it, and never over a name taken meanwhile (docs/guidelines/agents.md A11).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use super::*;
use crate::mcp::files::FilesRoot;

fn root() -> (tempfile::TempDir, tempfile::TempDir, FilesRoot) {
    let account = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let root = FilesRoot::open(dir.path(), account.path()).unwrap();
    (account, dir, root)
}

/// Only `kept` is left in `dir`, beside an empty scratch directory.
fn holds_only(dir: &Path, kept: &[&str]) -> bool {
    let names = |dir: &Path| {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name != ".flare-scratch")
            .collect();
        names.sort();
        names
    };
    names(dir) == kept && names(&dir.join(".flare-scratch")).is_empty()
}

#[tokio::test]
async fn a_name_taken_during_the_transfer_is_file_refused() {
    let (_account, dir, root) = root();
    let target = root.create_target("late.bin").unwrap();
    let late = dir.path().join("late.bin");
    let saved = save(target, move |file| {
        std::fs::write(&late, b"theirs").unwrap();
        file.write_all(b"ours").unwrap();
        Ok(4)
    })
    .await;
    assert_eq!(saved, Err(HostError::FileRefused));
    assert_eq!(
        std::fs::read(dir.path().join("late.bin")).unwrap(),
        b"theirs"
    );
    assert!(holds_only(dir.path(), &["late.bin"]));
}

#[tokio::test]
async fn a_save_that_ends_before_its_write_finishes_never_publishes() {
    let (_account, dir, root) = root();
    let target = root.create_target("slow.bin").unwrap();
    let (finish, gate) = mpsc::channel::<()>();
    let work = save(target, move |file| {
        gate.recv().unwrap();
        file.write_all(b"late").unwrap();
        Ok(4)
    });
    // The call is cancelled while the worker still writes.
    assert!(
        tokio::time::timeout(Duration::from_millis(50), work)
            .await
            .is_err()
    );
    finish.send(()).unwrap();
    let settled = tokio::time::timeout(Duration::from_secs(5), async {
        while !holds_only(dir.path(), &[]) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        settled.is_ok(),
        "the worker published or left its scratch file"
    );
}

#[tokio::test]
async fn a_finished_write_is_published_with_its_size() {
    let (_account, dir, root) = root();
    let target = root.create_target("done.bin").unwrap();
    let saved = save(target, |file| {
        file.write_all(b"whole").unwrap();
        Ok(5)
    })
    .await;
    assert_eq!(saved, Ok(("done.bin".to_owned(), 5)));
    assert_eq!(
        std::fs::read(dir.path().join("done.bin")).unwrap(),
        b"whole"
    );
    assert!(holds_only(dir.path(), &["done.bin"]));
}
