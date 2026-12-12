//! Host paths stay inside the operator's root (docs/guidelines/agents.md A11).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};

use super::*;

fn private_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn root() -> (tempfile::TempDir, tempfile::TempDir, FilesRoot) {
    let account = tempfile::tempdir().unwrap();
    let dir = private_dir();
    let root = FilesRoot::open(dir.path(), account.path()).unwrap();
    (account, dir, root)
}

/// The scratch files any request left.
fn scratch_files(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir.join(".flare-scratch"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect()
}

#[test]
fn a_root_is_private_and_apart_from_the_account() {
    let account = tempfile::tempdir().unwrap();
    let inside = account.path().join("agents");
    fs::create_dir(&inside).unwrap();
    fs::set_permissions(&inside, fs::Permissions::from_mode(0o700)).unwrap();
    // Inside, around or equal to the account directory.
    assert!(FilesRoot::open(&inside, account.path()).is_err());
    assert!(FilesRoot::open(account.path(), &inside).is_err());
    assert!(FilesRoot::open(account.path(), account.path()).is_err());
    // The same directory named through a symlink is still the same one.
    let other = tempfile::tempdir().unwrap();
    symlink(account.path(), other.path().join("alias")).unwrap();
    assert!(FilesRoot::open(&other.path().join("alias"), account.path()).is_err());
    let open = tempfile::tempdir().unwrap();
    fs::set_permissions(open.path(), fs::Permissions::from_mode(0o770)).unwrap();
    assert!(FilesRoot::open(open.path(), account.path()).is_err());
    assert!(FilesRoot::open(&open.path().join("missing"), account.path()).is_err());
    let file = open.path().join("file");
    fs::write(&file, b"x").unwrap();
    assert!(FilesRoot::open(&file, account.path()).is_err());
}

#[test]
fn the_scratch_directory_is_a_private_directory_of_its_own() {
    let account = tempfile::tempdir().unwrap();
    // Made on first use, mode 0700.
    let fresh = private_dir();
    FilesRoot::open(fresh.path(), account.path()).unwrap();
    let made = fs::symlink_metadata(fresh.path().join(".flare-scratch")).unwrap();
    assert!(made.is_dir());
    assert_eq!(made.permissions().mode() & 0o777, 0o700);
    // A symlink, a file or a directory others may enter is refused.
    let linked = private_dir();
    let elsewhere = private_dir();
    symlink(elsewhere.path(), linked.path().join(".flare-scratch")).unwrap();
    assert!(FilesRoot::open(linked.path(), account.path()).is_err());
    let file = private_dir();
    fs::write(file.path().join(".flare-scratch"), b"x").unwrap();
    assert!(FilesRoot::open(file.path(), account.path()).is_err());
    let shared = private_dir();
    fs::create_dir(shared.path().join(".flare-scratch")).unwrap();
    fs::set_permissions(
        shared.path().join(".flare-scratch"),
        fs::Permissions::from_mode(0o750),
    )
    .unwrap();
    assert!(FilesRoot::open(shared.path(), account.path()).is_err());
}

#[test]
fn startup_sweeps_only_stale_scratch_files() {
    let account = tempfile::tempdir().unwrap();
    let dir = private_dir();
    FilesRoot::open(dir.path(), account.path()).unwrap();
    let scratch = dir.path().join(".flare-scratch");
    let stale = scratch.join(".flare-0000000000000001.part");
    let recent = scratch.join(".flare-0000000000000002.part");
    let other = scratch.join("notes.txt");
    for path in [&stale, &recent, &other] {
        fs::write(path, b"x").unwrap();
    }
    let old = SystemTime::now() - std::time::Duration::from_secs(2 * 60 * 60);
    for path in [&stale, &other] {
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
    FilesRoot::open(dir.path(), account.path()).unwrap();
    assert!(!stale.exists());
    assert!(recent.exists() && other.exists());
}

#[test]
fn sources_are_regular_files_inside_the_root_named_without_a_symlink() {
    let (_account, dir, root) = root();
    fs::create_dir(dir.path().join("docs")).unwrap();
    fs::write(dir.path().join("docs/report.pdf"), b"%PDF").unwrap();
    let source = root.open_source("docs/report.pdf").unwrap();
    assert_eq!((source.size, source.name.as_str()), (4, "report.pdf"));
    let absolute = dir.path().join("docs/report.pdf");
    assert!(root.open_source(absolute.to_str().unwrap()).is_ok());
    assert!(root.open_source("./docs/./report.pdf").is_ok());

    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("secret"), b"key").unwrap();
    symlink(outside.path().join("secret"), dir.path().join("link")).unwrap();
    symlink(
        dir.path().join("docs/report.pdf"),
        dir.path().join("inner-link"),
    )
    .unwrap();
    symlink(outside.path(), dir.path().join("away")).unwrap();
    // A parent symlink that stays inside the root is refused all the same.
    symlink(dir.path().join("docs"), dir.path().join("inner-dir")).unwrap();
    fs::write(dir.path().join(".flare-scratch/held.part"), b"x").unwrap();
    let fifo = dir.path().join("fifo");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    for refused in [
        "../secret",
        "docs/../../secret",
        "docs/../docs/report.pdf",
        outside.path().join("secret").to_str().unwrap(),
        "link",
        "inner-link",
        "away/secret",
        "inner-dir/report.pdf",
        "docs/report.pdf/x",
        ".flare-scratch/held.part",
        "fifo",
        "docs",
        "missing",
        ".",
        "",
    ] {
        assert_eq!(root.open_source(refused).err(), Some(Refused), "{refused}");
    }
}

#[test]
fn a_target_never_overwrites_and_publishes_whole() {
    let (_account, dir, root) = root();
    fs::write(dir.path().join("taken.bin"), b"keep").unwrap();
    assert!(root.create_target("taken.bin").is_err());
    assert_eq!(fs::read(dir.path().join("taken.bin")).unwrap(), b"keep");
    let outside = tempfile::tempdir().unwrap();
    symlink(outside.path(), dir.path().join("away")).unwrap();
    fs::create_dir(dir.path().join("docs")).unwrap();
    symlink(dir.path().join("docs"), dir.path().join("inner-dir")).unwrap();
    for refused in [
        "away/new.bin",
        "inner-dir/new.bin",
        "../new.bin",
        "missing/new.bin",
        ".flare-scratch/new.bin",
        ".",
    ] {
        assert!(root.create_target(refused).is_err(), "{refused}");
    }
    assert!(scratch_files(dir.path()).is_empty());

    let mut target = root.create_target("docs/new.bin").unwrap();
    target.file().write_all(b"whole").unwrap();
    let [part] = &scratch_files(dir.path())[..] else {
        panic!("one scratch file per request");
    };
    assert_eq!(
        fs::metadata(part).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(!dir.path().join("docs/new.bin").exists());
    target.sync().unwrap();
    assert_eq!(target.publish().unwrap(), "docs/new.bin");
    assert_eq!(fs::read(dir.path().join("docs/new.bin")).unwrap(), b"whole");
    assert!(scratch_files(dir.path()).is_empty());
    // An abandoned target leaves nothing.
    drop(root.create_target("dropped.bin").unwrap());
    assert!(scratch_files(dir.path()).is_empty());
    assert!(!dir.path().join("dropped.bin").exists());
}

#[test]
fn an_existing_part_and_an_overlapping_save_are_left_alone() {
    let (_account, dir, root) = root();
    // The operator's own file named like an old scratch file survives.
    fs::write(dir.path().join("new.bin.part"), b"mine").unwrap();
    let mut first = root.create_target("new.bin").unwrap();
    let mut second = root.create_target("new.bin").unwrap();
    first.file().write_all(b"one").unwrap();
    second.file().write_all(b"two").unwrap();
    assert_eq!(scratch_files(dir.path()).len(), 2);
    assert_eq!(first.publish().unwrap(), "new.bin");
    // The later save finds the name taken and publishes nothing.
    assert_eq!(second.publish(), Err(Refused));
    assert_eq!(fs::read(dir.path().join("new.bin")).unwrap(), b"one");
    assert_eq!(fs::read(dir.path().join("new.bin.part")).unwrap(), b"mine");
    assert!(scratch_files(dir.path()).is_empty());
}

#[test]
fn a_destination_moved_before_publication_is_refused_and_taken_back() {
    let (_account, dir, root) = root();
    let outside = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("docs")).unwrap();
    let mut target = root.create_target("docs/new.bin").unwrap();
    target.file().write_all(b"whole").unwrap();
    // The checked directory moves away and a symlink out takes its name.
    fs::rename(dir.path().join("docs"), dir.path().join("moved")).unwrap();
    symlink(outside.path(), dir.path().join("docs")).unwrap();
    assert_eq!(target.publish(), Err(Refused));
    assert!(!dir.path().join("moved/new.bin").exists());
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    assert!(scratch_files(dir.path()).is_empty());
}
