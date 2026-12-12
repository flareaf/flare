//! A progressive receipt follows its exact transfer (docs/guidelines/
//! envelopes.md E12; delivery.md D13): it persists the token-only mode
//! while that transfer runs, becomes payable only as that transfer
//! settles cached, and goes when that transfer does.

use std::path::Path;

use rusqlite::Connection;

use super::*;
use crate::blob::BlobRef;
use crate::store::attachments::incoming::{bind, get, set_state, want};
use crate::store::attachments::{self, Incoming};
use crate::store::history::rows::tests::{GROUP, live, store};
use crate::store::messages::State;

fn video() -> Incoming {
    Incoming {
        blob: BlobRef {
            blob_id: GROUP.into(),
            digest: Some([7; 32]),
            key: [9; 32],
            plain_len: 700,
        },
        media_type: "video/mp4".into(),
        name: None,
        width: None,
        height: None,
        duration_ms: None,
        waveform: None,
        thumbnail: None,
        alt: None,
        sealed_len: crate::blob::padme::sealed_len(700),
        gone: false,
        long_form: false,
        pages: None,
        cover: None,
        progressive: Some(vec![7; 32]),
    }
}

/// A received video bound to `transfer`, as the cache worker binds it.
fn bound(conn: &Connection, n: u8, transfer: &str) -> Result<File, StoreError> {
    let message = live(conn, "local", n, u64::from(n), State::Received)?
        .message
        .id;
    attachments::insert(conn, "local", &message, u64::from(n), &[video()])?;
    assert!(want(conn, "local", &message, 0, 1)?);
    let file = get(conn, "local", &message, 0, 1)?.ok_or(StoreError::Db)?;
    let path = format!("media/{transfer}.sealed");
    assert!(bind(conn, &file, transfer, Path::new(&path))?);
    get(conn, "local", &message, 0, 1)?.ok_or(StoreError::Db)
}

fn held(conn: &Connection) -> Result<i64, StoreError> {
    Ok(
        conn.query_row("SELECT count(*) FROM progressive_reads", [], |row| {
            row.get(0)
        })?,
    )
}

fn cache(conn: &Connection, file: &File) -> Result<(), StoreError> {
    assert!(set_state(conn, file, AttachmentState::Cached, Some(0))?);
    settle(conn, file, AttachmentState::Cached)
}

#[test]
fn another_copy_settling_keeps_a_running_transfers_receipt() -> Result<(), StoreError> {
    let conn = store()?;
    let running = bound(&conn, 1, "ta")?;
    assert!(begin(&conn, &running)?);
    assert!(resumes(&conn, &running)?);
    let other = bound(&conn, 2, "tb")?;
    assert!(begin(&conn, &other)?);
    cache(&conn, &other)?;
    // The other copy's settlement wakes the payer: only it is payable, and
    // the running transfer keeps its receipt and its token-only mode.
    let owed = next(&conn, 1)?.ok_or(StoreError::Db)?;
    assert_eq!(owed.transfer_id, "tb");
    assert_eq!(owed.path, Path::new("media/tb.sealed"));
    paid(&conn, &owed)?;
    assert!(next(&conn, 1)?.is_none());
    assert_eq!(held(&conn)?, 1);
    assert!(resumes(&conn, &running)?);
    Ok(())
}

#[test]
fn a_crash_between_rename_and_settlement_keeps_the_receipt() -> Result<(), StoreError> {
    let conn = store()?;
    let file = bound(&conn, 1, "ta")?;
    assert!(begin(&conn, &file)?);
    // The rename happened and the commit did not: the row is still
    // downloading. Startup sweeps, and the receipt stays unpayable.
    assert!(next(&conn, 1)?.is_none());
    assert_eq!(held(&conn)?, 1);
    // A retry keeps the transfer, so it resumes token-only.
    assert!(set_state(&conn, &file, AttachmentState::Remote, None)?);
    let retried = get(&conn, "local", &file.message_id, 0, 1)?.ok_or(StoreError::Db)?;
    assert!(resumes(&conn, &retried)?);
    assert!(next(&conn, 1)?.is_none());
    // Recovery settles the copy cached, and the receipt in the same commit.
    assert!(set_state(
        &conn,
        &retried,
        AttachmentState::Downloading,
        None
    )?);
    let recovered = get(&conn, "local", &file.message_id, 0, 1)?.ok_or(StoreError::Db)?;
    cache(&conn, &recovered)?;
    assert!(!resumes(&conn, &recovered)?);
    let owed = next(&conn, 1)?.ok_or(StoreError::Db)?;
    assert_eq!((owed.transfer_id.as_str(), owed.index), ("ta", 0));
    // Deferred, it waits; due, it comes back.
    defer(&conn, &owed, 50)?;
    assert!(next(&conn, 49)?.is_none());
    assert_eq!(next_due(&conn)?, Some(50));
    assert_eq!(next(&conn, 50)?.map(|owed| owed.attempts), Some(1));
    Ok(())
}

#[test]
fn a_receipt_goes_with_its_transfer() -> Result<(), StoreError> {
    let conn = store()?;
    // Only the transfer the row is bound to can begin.
    let file = bound(&conn, 1, "ta")?;
    let stale = File {
        transfer_id: Some("old".into()),
        ..get(&conn, "local", &file.message_id, 0, 1)?.ok_or(StoreError::Db)?
    };
    assert!(!begin(&conn, &stale)?);
    assert_eq!(held(&conn)?, 0);
    // Failed (tampered or gone), it never becomes payable.
    assert!(begin(&conn, &file)?);
    settle(&conn, &file, AttachmentState::Failed)?;
    assert_eq!(held(&conn)?, 0);
    // Gone on as an ordinary signed read, it owes nothing more.
    let other = bound(&conn, 2, "tb")?;
    assert!(begin(&conn, &other)?);
    forget(&conn, &other)?;
    assert!(!resumes(&conn, &other)?);
    assert_eq!(held(&conn)?, 0);
    // A cached copy whose ownership is retired (cleared, or tapped again
    // with its copy missing) owes nothing.
    let third = bound(&conn, 3, "tc")?;
    assert!(begin(&conn, &third)?);
    cache(&conn, &third)?;
    assert!(want(&conn, "local", &third.message_id, 0, 1)?);
    assert!(next(&conn, 1)?.is_none());
    assert_eq!(held(&conn)?, 0);
    // The row deleted with its message takes its receipt along.
    let fourth = bound(&conn, 4, "td")?;
    assert!(begin(&conn, &fourth)?);
    conn.execute("DELETE FROM messages WHERE id = ?1", [&fourth.message_id])?;
    assert_eq!(held(&conn)?, 0);
    Ok(())
}
