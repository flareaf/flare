//! Verified-prefix video playback: admission of an explicit Play, the one
//! short-lived foreground lease per Core and its bounded local reads,
//! coordinated with the cache worker that owns the row's single transfer
//! (docs/guidelines/app.md F8; envelopes.md E2, E3, E12; delivery.md D13).
//! Only a Play reaches here; automatic downloads, save, forward and the
//! index never mint a lease, and none of this crosses the bridge but the
//! lease's opaque id and the codecs. Each Play is an attempt the caller
//! names: it can be ended before its lease exists, a newer one supersedes
//! it, and its demand for the row is its own, given back when it ends.

mod attempt;
mod authorize;
mod demand;
mod expiry;
mod job;
mod lease;
mod mp4;
mod playback;
mod reader;
mod switch;

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use subtle::ConstantTimeEq;
use tokio::sync::watch;
use tokio::time::Instant;
use zeroize::Zeroizing;

use crate::blob::segments::Commitments;
use crate::codec::unb64url;
use crate::session::Net;
use crate::store::attachments::incoming::File;

pub(crate) use mp4::codecs;

pub(crate) const MP4: &str = "video/mp4";
/// How long a local read waits for the verified prefix to reach it.
const READ_WAIT: Duration = Duration::from_secs(3);
/// How long a Play waits for its first authenticated group.
const BEGIN_WAIT: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(50);
/// A lease no read has used for this long is gone.
const IDLE: Duration = Duration::from_secs(120);
const IN_FLIGHT: usize = 2;
/// The widest local read, in file bytes.
const MAX_SPAN: u64 = 1 << 20;
/// How often a waiting read checks again what authorizes it.
const RECHECK: Duration = Duration::from_millis(250);

/// One row's transfer identity: its coordinates and its pointer's digest.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct FileKey {
    pub(crate) chat_id: String,
    pub(crate) message_id: String,
    pub(crate) index: u32,
    pub(crate) digest: [u8; 32],
}

impl FileKey {
    fn of(file: &File) -> Option<Self> {
        Some(Self {
            chat_id: file.chat_id.clone(),
            message_id: file.message_id.clone(),
            index: file.index,
            digest: file.blob.digest?,
        })
    }
}

/// What the transfer has proven so far. `verified` counts sealed bytes in
/// whole checked groups from the start, never bytes merely received.
#[derive(Clone, Debug, Default)]
pub(crate) struct Coverage {
    pub verified: u64,
    /// Group 0's MP4 check: `None` until it ran, then the codecs or none.
    pub codecs: Option<Option<String>>,
    pub end: End,
    /// A commitment or tag failed, in the writer or in a lease's reread:
    /// that copy is never served, cached or counted.
    pub tampered: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum End {
    #[default]
    Running,
    Complete,
    Failed,
}

#[derive(Default)]
pub(crate) struct Transfer {
    coverage: watch::Sender<Coverage>,
}

impl Transfer {
    pub(crate) fn verified(&self, verified: u64) {
        self.coverage.send_modify(|held| held.verified = verified);
    }

    pub(crate) fn checked(&self, codecs: Option<String>) {
        self.coverage.send_modify(|held| held.codecs = Some(codecs));
    }

    /// The first end wins: a failure after completion changes nothing.
    pub(crate) fn end(&self, end: End) {
        self.coverage.send_if_modified(|held| {
            let running = held.end == End::Running;
            if running {
                held.end = end;
            }
            running
        });
    }

    /// The copy failed its check. Unlike an end, this lands after
    /// completion too, for the owner to fail and discard that copy.
    pub(crate) fn tampered(&self) {
        self.coverage.send_modify(|held| {
            held.tampered = true;
            if held.end == End::Running {
                held.end = End::Failed;
            }
        });
    }

    pub(crate) fn is_tampered(&self) -> bool {
        self.coverage.borrow().tampered
    }

    /// Still a source of bytes: not failed, not tampered.
    fn serving(&self) -> bool {
        let held = self.coverage.borrow();
        !held.tampered && held.end != End::Failed
    }
}

/// The Core's playback state: running cache jobs by row, the one Play
/// waiting for the worker, the recent Play attempts, and the one live
/// lease.
#[derive(Default)]
pub(crate) struct Leases {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    lease: Option<Lease>,
    jobs: HashMap<FileKey, job::Job>,
    /// The row the open attempt waits for the worker to start, and which.
    asked: Option<(FileKey, u64)>,
    /// That attempt's writer, kept for it even if the job ends before the
    /// attempt looks.
    handed: Option<(u64, job::Writer)>,
    /// The one open attempt: the newest; every older one is closed.
    open: Option<attempt::Attempt>,
    /// Ids of recently closed attempts, oldest first, so a late Begin or
    /// End is still recognized. The open attempt is never among them.
    closed: VecDeque<String>,
    /// The number of attempts opened so far.
    plays: u64,
}

struct Lease {
    id: [u8; 32],
    view: View,
    used: Instant,
}

/// What one read needs, cloned out of the lease so no lock is held while
/// it waits or reads.
#[derive(Clone)]
struct View {
    file: FileKey,
    mls_group_id: Vec<u8>,
    net: Arc<Net>,
    transfer_id: String,
    path: PathBuf,
    key: Zeroizing<[u8; 32]>,
    commitments: Commitments,
    plain_len: u64,
    transfer: Arc<Transfer>,
    in_flight: Arc<AtomicUsize>,
    /// The attempt this lease serves.
    attempt: u64,
    /// Set once the lease is ended, replaced or idle; wakes waiting reads.
    revoked: Arc<watch::Sender<bool>>,
}

/// A read's place among a lease's two at a time.
struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Leases {
    /// The live lease `id`, or the demand an idle one gave back as it went.
    fn view(&self, id: &str) -> Result<View, Option<FileKey>> {
        let id = unb64url(id).filter(|id| id.len() == 32).ok_or(None)?;
        let mut state = self.state.lock().map_err(|_| None)?;
        let lease = state.lease.as_mut().ok_or(None)?;
        if !bool::from(lease.id.ct_eq(&id[..])) {
            return Err(None);
        }
        if lease.used.elapsed() >= IDLE {
            return Err(state.take_lease());
        }
        lease.used = Instant::now();
        Ok(lease.view.clone())
    }

    fn is_current(&self, view: &View) -> bool {
        self.state
            .lock()
            .is_ok_and(|state| state.holds(view) && !*view.revoked.borrow())
    }

    /// End `view`'s lease if it is still the live one, waking its reads.
    fn retire(&self, view: &View) -> Option<FileKey> {
        let mut state = self.state.lock().ok()?;
        if state.holds(view) {
            state.take_lease()
        } else {
            None
        }
    }
}

impl State {
    fn holds(&self, view: &View) -> bool {
        self.lease
            .as_ref()
            .is_some_and(|lease| Arc::ptr_eq(&lease.view.in_flight, &view.in_flight))
    }

    /// End the live lease and wake its reads. Its attempt stays open for a
    /// continuation, but no longer demands the row: the demand it gives
    /// back is returned to be lowered.
    fn take_lease(&mut self) -> Option<FileKey> {
        let lease = self.lease.take()?;
        lease.view.revoked.send_replace(true);
        self.open
            .as_mut()
            .filter(|attempt| attempt.seq == lease.view.attempt)
            .and_then(attempt::Attempt::give_back)
    }
}

impl View {
    fn slot(&self) -> Option<Slot> {
        self.in_flight
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |held| {
                (held < IN_FLIGHT).then_some(held + 1)
            })
            .ok()
            .map(|_| Slot(Arc::clone(&self.in_flight)))
    }
}
