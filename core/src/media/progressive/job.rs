//! The cache worker's jobs as playback sees them (docs/guidelines/app.md
//! F8; envelopes.md E12; delivery.md D13): which row each running job
//! fetches, and whether it is the row's one progressive writer. A Play asks
//! for a row as its attempt; the job that then starts for that row becomes
//! the writer and is handed to that attempt alone, named by the session,
//! transfer id and path it writes, so a lease is only ever minted for the
//! copy that writer verified. A closed attempt leaves no ask behind.

use std::path::PathBuf;
use std::sync::Arc;

use super::{End, FileKey, Leases, Transfer};
use crate::session::Net;
use crate::store::attachments::incoming::File;

pub(super) enum Job {
    Ordinary,
    Progressive(Writer),
}

/// A progressive writer: its coverage, and the exact copy it writes.
#[derive(Clone)]
pub(super) struct Writer {
    pub transfer: Arc<Transfer>,
    /// The worker session's `Net`, by address: compared, never followed.
    net: usize,
    transfer_id: Option<String>,
    path: Option<PathBuf>,
}

impl Writer {
    /// This writer writes `row`'s current copy for the session on `net`.
    pub(super) fn writes(&self, net: &Arc<Net>, row: &File) -> bool {
        self.net == Arc::as_ptr(net) as usize
            && self.transfer_id.is_some()
            && self.transfer_id == row.transfer_id
            && self.path.is_some()
            && self.path == row.path
    }
}

pub(super) enum Asked {
    Ordinary,
    Running(Writer),
    Waiting,
}

/// The worker's hold on a row's transfer, given back when dropped.
pub(crate) struct JobGuard<'a> {
    leases: &'a Leases,
    key: Option<FileKey>,
    transfer: Option<Arc<Transfer>>,
}

impl JobGuard<'_> {
    pub(crate) fn transfer(&self) -> Option<&Arc<Transfer>> {
        self.transfer.as_ref()
    }
}

impl Drop for JobGuard<'_> {
    fn drop(&mut self) {
        if let Some(transfer) = &self.transfer {
            transfer.end(End::Failed);
        }
        if let (Some(key), Ok(mut state)) = (self.key.take(), self.leases.state.lock()) {
            state.jobs.remove(&key);
        }
    }
}

impl Leases {
    /// Called as a cache job starts on the session `net`: the open attempt
    /// waiting on this row, or a `resume` of a transfer that was
    /// progressive, makes it the progressive writer; any other job is
    /// ordinary and only joined.
    pub(crate) fn start(&self, net: &Net, file: &File, resume: bool) -> JobGuard<'_> {
        let key = FileKey::of(file);
        let mut transfer = None;
        if let (Some(key), Ok(mut state)) = (&key, self.state.lock()) {
            let asked = state
                .asked
                .as_ref()
                .filter(|(asked, seq)| asked == key && state.current(*seq))
                .map(|(_, seq)| *seq);
            let job = if asked.is_some() || resume {
                let writer = Writer {
                    transfer: Arc::new(Transfer::default()),
                    net: std::ptr::from_ref(net) as usize,
                    transfer_id: file.transfer_id.clone(),
                    path: file.path.clone(),
                };
                if let Some(seq) = asked {
                    state.asked = None;
                    state.handed = Some((seq, writer.clone()));
                }
                transfer = Some(Arc::clone(&writer.transfer));
                Job::Progressive(writer)
            } else {
                Job::Ordinary
            };
            state.jobs.insert(key.clone(), job);
        }
        JobGuard {
            leases: self,
            key,
            transfer,
        }
    }

    /// Attempt `seq` asks for `key`: joins a running job, or waits for the
    /// worker to start one for it.
    pub(super) fn ask(&self, key: &FileKey, seq: u64) -> Option<Asked> {
        let mut state = self.state.lock().ok()?;
        Some(match state.jobs.get(key) {
            Some(Job::Ordinary) => Asked::Ordinary,
            Some(Job::Progressive(writer)) => Asked::Running(writer.clone()),
            None => {
                state.asked = Some((key.clone(), seq));
                Asked::Waiting
            }
        })
    }

    /// What took attempt `seq`'s ask for `key`: its writer, `Some(None)`
    /// for an ordinary job, `None` while nothing has.
    pub(super) fn taken(&self, key: &FileKey, seq: u64) -> Option<Option<Writer>> {
        let mut state = self.state.lock().ok()?;
        if let Some((_, writer)) = state.handed.take_if(|(held, _)| *held == seq) {
            return Some(Some(writer));
        }
        match state.jobs.get(key) {
            Some(Job::Progressive(writer)) => Some(Some(writer.clone())),
            Some(Job::Ordinary) => Some(None),
            None => None,
        }
    }

    pub(super) fn unask(&self, seq: u64) {
        if let Ok(mut state) = self.state.lock() {
            state.forget_ask(seq);
        }
    }
}

impl super::State {
    /// Drop attempt `seq`'s pending ask and handoff.
    pub(super) fn forget_ask(&mut self, seq: u64) {
        if self.asked.as_ref().is_some_and(|(_, held)| *held == seq) {
            self.asked = None;
        }
        if self.handed.as_ref().is_some_and(|(held, _)| *held == seq) {
            self.handed = None;
        }
    }
}
