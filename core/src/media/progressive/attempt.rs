//! Play attempts (docs/guidelines/app.md F8): the caller names each Play
//! before native waits for anything, so a stopped, hidden or replaced Play
//! can be ended while it is still pending. The newest attempt supersedes
//! every older one; a closed attempt never mints a lease, never replaces a
//! newer one and never continues, and an id is used once. The one open
//! attempt is held apart from the ids of closed ones, which alone are
//! capped, so no number of unknown ids can push it out.

use std::sync::Arc;

use subtle::ConstantTimeEq;
use tokio::sync::watch;

use super::{FileKey, Leases, State, Transfer};
use crate::codec::unb64url;
use crate::session::Net;

const HISTORY: usize = 16;

pub(super) struct Attempt {
    id: String,
    pub(super) seq: u64,
    /// Rung when the attempt closes, ending a Begin still waiting.
    cancel: watch::Sender<bool>,
    net: Arc<Net>,
    key: FileKey,
    /// The attempt holds the row's Play demand.
    demand: bool,
    transfer: Option<Arc<Transfer>>,
    transfer_id: Option<String>,
    /// Begun on a row that had failed: this Play is the person's retry.
    retry: bool,
}

impl Attempt {
    /// Stop demanding the row; the key, if the demand was held.
    pub(super) fn give_back(&mut self) -> Option<FileKey> {
        std::mem::take(&mut self.demand).then(|| self.key.clone())
    }
}

/// What a Begin opens its attempt with.
pub(super) struct Opening {
    pub key: FileKey,
    pub net: Arc<Net>,
    pub transfer_id: Option<String>,
    pub retry: bool,
    /// The Play asks for a lease, so a demand an older attempt of the same
    /// row held passes to it rather than being lowered and raised again.
    pub lease: bool,
}

/// What a continuation needs of its attempt.
pub(super) struct Snapshot {
    pub seq: u64,
    pub key: FileKey,
    pub net: Arc<Net>,
    pub transfer: Option<Arc<Transfer>>,
    pub transfer_id: Option<String>,
    pub retry: bool,
}

/// An id the caller may name an attempt with.
pub(super) fn valid(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|byte| byte.is_ascii_graphic())
}

impl State {
    fn open_mut(&mut self, seq: u64) -> Option<&mut Attempt> {
        self.open.as_mut().filter(|attempt| attempt.seq == seq)
    }

    /// Attempt `seq` is the open one: not ended, not superseded.
    pub(super) fn current(&self, seq: u64) -> bool {
        self.open.as_ref().is_some_and(|attempt| attempt.seq == seq)
    }

    /// Attempt `seq` is open and still on `net`.
    pub(super) fn current_on(&self, seq: u64, net: &Arc<Net>) -> bool {
        self.open
            .as_ref()
            .is_some_and(|attempt| attempt.seq == seq && Arc::ptr_eq(&attempt.net, net))
    }

    fn holds_demand(&self, key: &FileKey) -> bool {
        self.open
            .as_ref()
            .is_some_and(|attempt| attempt.demand && attempt.key == *key)
    }

    fn known(&self, id: &str) -> bool {
        self.open.as_ref().is_some_and(|attempt| attempt.id == id)
            || self.closed.iter().any(|closed| closed == id)
    }

    /// Close attempt `seq`: wake its Begin, end its lease, drop its ask,
    /// and give back its demand.
    fn close(&mut self, seq: u64) -> Option<FileKey> {
        if !self.current(seq) {
            return None;
        }
        let mut key = None;
        if self
            .lease
            .as_ref()
            .is_some_and(|lease| lease.view.attempt == seq)
        {
            key = self.take_lease();
        }
        self.forget_ask(seq);
        let mut attempt = self.open.take()?;
        attempt.cancel.send_replace(true);
        key = key.or_else(|| attempt.give_back());
        self.remember(attempt.id);
        key
    }

    fn remember(&mut self, id: String) {
        self.closed.push_back(id);
        while self.closed.len() > HISTORY {
            self.closed.pop_front();
        }
    }
}

impl Leases {
    /// Open attempt `id`, superseding the open one. `None` when the id was
    /// used or ended already. Returns its number, the signal that it
    /// closed, and the demand the superseded attempt gave back.
    pub(super) fn register(
        &self,
        id: &str,
        opening: Opening,
    ) -> Option<(u64, watch::Receiver<bool>, Option<FileKey>)> {
        let mut state = self.state.lock().ok()?;
        if state.known(id) {
            return None;
        }
        let (mut released, mut inherited) = (None, false);
        if let Some(old) = state.open.as_ref().map(|attempt| attempt.seq) {
            match state.close(old) {
                Some(key) if opening.lease && key == opening.key => inherited = true,
                key => released = key,
            }
        }
        state.plays += 1;
        let seq = state.plays;
        let (cancel, closed) = watch::channel(false);
        state.open = Some(Attempt {
            id: id.to_owned(),
            seq,
            cancel,
            net: opening.net,
            key: opening.key,
            demand: inherited,
            transfer: None,
            transfer_id: opening.transfer_id,
            retry: opening.retry,
        });
        Some((seq, closed, released))
    }

    /// End the lease or attempt `id`: whether something open ended, and
    /// the demand to lower. An unknown id is remembered as ended, so a
    /// Begin that arrives after its End opens nothing.
    pub(super) fn end(&self, id: &str) -> (bool, Option<FileKey>) {
        let Ok(mut state) = self.state.lock() else {
            return (false, None);
        };
        let lease = unb64url(id).filter(|raw| raw.len() == 32).and_then(|raw| {
            state
                .lease
                .as_ref()
                .filter(|lease| bool::from(lease.id.ct_eq(&raw[..])))
                .map(|lease| lease.view.attempt)
        });
        let open = state
            .open
            .as_ref()
            .filter(|attempt| attempt.id == id)
            .map(|attempt| attempt.seq);
        if let Some(seq) = lease.or(open) {
            return (true, state.close(seq));
        }
        if valid(id) && !state.known(id) {
            state.remember(id.to_owned());
        }
        (false, None)
    }

    pub(super) fn is_open(&self, seq: u64) -> bool {
        self.state.lock().is_ok_and(|state| state.current(seq))
    }

    /// Mark the open attempt `seq` as holding its row's demand.
    pub(super) fn set_demand(&self, seq: u64) {
        if let Ok(mut state) = self.state.lock()
            && let Some(attempt) = state.open_mut(seq)
        {
            attempt.demand = true;
        }
    }

    /// The attempt goes on without demanding its row (a whole copy plays).
    pub(super) fn drop_demand(&self, seq: u64) -> Option<FileKey> {
        self.state.lock().ok()?.open_mut(seq)?.give_back()
    }

    pub(super) fn close(&self, seq: u64) -> Option<FileKey> {
        self.state.lock().ok()?.close(seq)
    }

    /// Close the open attempt if its row is one `withdrawn` names: its copy
    /// was cleared or expired, and its demand with it, in the transaction
    /// that holds the session lock now.
    pub(crate) fn withdraw(&self, withdrawn: impl Fn(&str, &str) -> bool) {
        if let Ok(mut state) = self.state.lock()
            && let Some(seq) = state
                .open
                .as_ref()
                .filter(|attempt| withdrawn(&attempt.key.chat_id, &attempt.key.message_id))
                .map(|attempt| attempt.seq)
        {
            // The store cleared the demand already; nothing is lowered.
            let _ = state.close(seq);
        }
    }

    /// The writer transfer attempt `seq` waits on, and its row's transfer
    /// id once a lease names it.
    pub(super) fn note(&self, seq: u64, transfer: &Arc<Transfer>, transfer_id: Option<&str>) {
        if let Ok(mut state) = self.state.lock()
            && let Some(attempt) = state.open_mut(seq)
        {
            attempt.transfer = Some(Arc::clone(transfer));
            if let Some(transfer_id) = transfer_id {
                attempt.transfer_id = Some(transfer_id.to_owned());
            }
        }
    }

    pub(super) fn holds_demand(&self, key: &FileKey) -> bool {
        self.state.lock().is_ok_and(|state| state.holds_demand(key))
    }

    /// The open attempt `id`, for a continuation.
    pub(super) fn snapshot(&self, id: &str) -> Option<Snapshot> {
        let state = self.state.lock().ok()?;
        let attempt = state.open.as_ref().filter(|attempt| attempt.id == id)?;
        Some(Snapshot {
            seq: attempt.seq,
            key: attempt.key.clone(),
            net: Arc::clone(&attempt.net),
            transfer: attempt.transfer.clone(),
            transfer_id: attempt.transfer_id.clone(),
            retry: attempt.retry,
        })
    }
}
