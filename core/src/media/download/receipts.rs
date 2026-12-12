//! The one payer of an account's progressive receipts: the signed read of
//! a stream's final byte that a progressive transfer owes its relay once
//! its whole verified copy is durably cached. Every build pays a receipt
//! it already owes, so a rollback strands none (docs/guidelines/delivery.md
//! D12–D13; envelopes.md E2, E12).

use std::path::Path;
use std::time::Duration;

use crate::blob::{BlobError, segment_read};
use crate::clock::unix_millis;
use crate::engine::Core;
use crate::media::cache_access::owned_path;
use crate::outcome::AttachmentState;
use crate::session::{Failure, Net};
use crate::store::StoreError;
use crate::store::attachments::incoming;
use crate::store::attachments::progressive::{self as stored, Owed};

/// The longest a deferred receipt waits, in seconds.
const MAX_BACKOFF: u64 = 3_600;
/// How long the payer waits after a local failure before looking again.
const AGAIN: Duration = Duration::from_secs(2);

enum Step {
    Pay(Owed),
    /// Nothing due: the next deferred receipt's time, if any.
    Wait(Option<u64>),
}

impl Core {
    /// Pays one receipt at a time, each chosen and checked under the
    /// session lock, then checked again just before each send of its
    /// signed read: the same account and session, the exact receipt, its
    /// transfer still cached, its message still visible before its cutoff,
    /// and its owned sealed file whole in place. A
    /// copy cleared, expired or replaced meanwhile is never paid for; a
    /// relay that no longer holds the blob is owed nothing.
    pub(super) async fn pay_receipts(&self, net: &Net) {
        let dir = self.media_cache_dir();
        loop {
            let wake = self.inner.cache_settled.notified();
            tokio::pin!(wake);
            wake.as_mut().enable();
            let step = self
                .with_session(|session| {
                    if !std::ptr::eq(session.net.as_ref(), net) || session.agent.is_some() {
                        return Ok(None);
                    }
                    let now = unix_millis();
                    Ok(Some(session.store.tx(|tx| choose(tx, &dir, now))?))
                })
                .await;
            let owed = match step {
                Ok(Some(Step::Pay(owed))) => owed,
                Ok(Some(Step::Wait(next))) => {
                    let wait =
                        next.map_or(MAX_BACKOFF * 1_000, |at| at.saturating_sub(unix_millis()));
                    let wait = Duration::from_millis(wait.min(MAX_BACKOFF * 1_000));
                    tokio::select! {
                        () = &mut wake => {}
                        () = tokio::time::sleep(wait) => {}
                    }
                    continue;
                }
                Ok(None) | Err(Failure::State) => return,
                Err(_) => {
                    tokio::time::sleep(AGAIN).await;
                    continue;
                }
            };
            // Asked again at the send itself, after the nonce wait and
            // before a 401's retry: a copy cleared meanwhile goes unpaid.
            let still = || async {
                self.with_session(|session| {
                    if !std::ptr::eq(session.net.as_ref(), net) || session.agent.is_some() {
                        return Ok(false);
                    }
                    let conn = session.store.conn();
                    Ok(stored::holds(conn, &owed)? && payable(conn, &owed, &dir, unix_millis())?)
                })
                .await
                .unwrap_or(false)
            };
            let result = segment_read::final_byte(net, &owed.blob_id, owed.sealed_len, still).await;
            let settled = self
                .with_session(|session| {
                    if !std::ptr::eq(session.net.as_ref(), net) {
                        return Err(Failure::State);
                    }
                    let conn = session.store.conn();
                    match result {
                        // Withdrawn: the next choice drops what may not be paid.
                        Ok(false) => (),
                        Ok(true) | Err(BlobError::Gone) => stored::paid(conn, &owed)?,
                        Err(error) => {
                            let delay = backoff(owed.attempts, &error).saturating_mul(1_000);
                            stored::defer(conn, &owed, unix_millis().saturating_add(delay))?;
                        }
                    }
                    Ok(())
                })
                .await;
            match settled {
                Ok(()) => (),
                Err(Failure::State) => return,
                Err(_) => tokio::time::sleep(AGAIN).await,
            }
        }
    }
}

/// The next due receipt that may still be paid; one that may not is
/// dropped on the way.
fn choose(conn: &rusqlite::Connection, dir: &Path, now: u64) -> Result<Step, StoreError> {
    while let Some(owed) = stored::next(conn, now)? {
        if payable(conn, &owed, dir, now)? {
            return Ok(Step::Pay(owed));
        }
        stored::paid(conn, &owed)?;
    }
    Ok(Step::Wait(stored::next_due(conn)?))
}

fn payable(
    conn: &rusqlite::Connection,
    owed: &Owed,
    dir: &Path,
    now: u64,
) -> Result<bool, StoreError> {
    let Some(row) = incoming::get(conn, &owed.chat_id, &owed.message_id, owed.index, now)? else {
        return Ok(false);
    };
    Ok(row.state == AttachmentState::Cached
        && row.blob.digest == Some(owed.digest)
        && row.blob.blob_id == owed.blob_id
        && row.transfer_id.as_deref() == Some(owed.transfer_id.as_str())
        && row.path.as_deref() == Some(owed.path.as_path())
        && owned_path(dir, &owed.transfer_id, &owed.path)
        && std::fs::symlink_metadata(&owed.path)
            .is_ok_and(|meta| meta.file_type().is_file() && meta.len() == owed.sealed_len))
}

/// Seconds before a receipt is tried again: the cell's Retry-After, or
/// doubling from two seconds up to an hour.
fn backoff(attempts: u32, error: &BlobError) -> u64 {
    match error {
        BlobError::Refused {
            retry_after: Some(seconds),
            ..
        } => (*seconds).clamp(1, MAX_BACKOFF),
        _ => 2u64
            .saturating_pow(attempts.saturating_add(1))
            .min(MAX_BACKOFF),
    }
}
