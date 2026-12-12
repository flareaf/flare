//! The loaded account's preview requests and ready snapshots, in memory
//! only: one per chat, a minute unconfirmed, ten minutes unsent, never past
//! the session that made them, and every result of a request no longer in
//! flight dropped (docs/guidelines/release.md R9; docs/guidelines/app.md
//! F2, F3; docs/guidelines/envelopes.md E11).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::Instant;

use super::outcome::{GeneratePreview, PreviewCard};
use super::policy::Target;
use super::snapshot::{self, Checked, LinkPreview};
use crate::codec::new_id;
use crate::session::Net;
use crate::text::format::TextFormat;

#[cfg(test)]
mod tests;

/// How long a request waits for its person's answer and the fresh checks.
const CONSENT_LIFETIME: Duration = Duration::from_secs(60);
/// How long a ready snapshot waits for its draft to be sent.
const READY_LIFETIME: Duration = Duration::from_secs(600);

/// The requests and snapshots of the loaded account.
#[derive(Default)]
pub(crate) struct Previews {
    tickets: Mutex<Vec<Ticket>>,
    /// Moves on every revocation of native authority: a withdrawn offer,
    /// suspension, teardown or a newly loaded account. An answer read
    /// under an older value no longer counts.
    epoch: AtomicU64,
    /// The cell's media answer as last recorded, written under the
    /// registry so a seal reads it in the same critical section.
    media: AtomicBool,
}

pub(super) struct Ticket {
    pub id: String,
    /// The session it belongs to: another account, a reload or a sign-out
    /// leaves it dead.
    pub net: Weak<Net>,
    pub chat_id: String,
    /// The saved draft revision the link was chosen in: any later write,
    /// a reply change included, makes the ticket stale.
    pub revision: u64,
    /// The cleaned draft text and grammar the link was chosen in.
    pub source: String,
    pub format: Option<TextFormat>,
    pub occurrence: u32,
    /// The link's exact spelling in `source`.
    pub destination: String,
    pub target: Target,
    pub since: Instant,
    pub stage: Stage,
}

pub(super) enum Stage {
    Prepared,
    Confirming,
    Fetching(Arc<Notify>),
    Ready(Checked),
}

/// A ready snapshot as its draft's commit sees it.
pub(crate) struct Ready {
    pub revision: u64,
    pub source: String,
    pub format: Option<TextFormat>,
    pub preview: LinkPreview,
}

impl Ticket {
    /// When an unconfirmed or fetching request ends, whatever it is doing.
    pub(super) fn deadline(&self) -> Instant {
        self.since + CONSENT_LIFETIME
    }

    fn live(&self, net: &Arc<Net>) -> bool {
        let lifetime = match self.stage {
            Stage::Ready(_) => READY_LIFETIME,
            _ => CONSENT_LIFETIME,
        };
        !net.access_lost()
            && self.since.elapsed() < lifetime
            && self
                .net
                .upgrade()
                .is_some_and(|owner| Arc::ptr_eq(&owner, net))
    }

    /// Ends any request in flight; its result is dropped.
    fn stop(&self) {
        if let Stage::Fetching(cancel) = &self.stage {
            cancel.notify_one();
        }
    }
}

impl Previews {
    fn held(&self) -> MutexGuard<'_, Vec<Ticket>> {
        self.tickets.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keeps `ticket` as its chat's one request, ending every other of that
    /// chat, of another session and every expired one.
    pub(super) fn start(&self, ticket: Ticket, net: &Arc<Net>) {
        let mut held = self.held();
        held.retain(|other| {
            let keep = other.chat_id != ticket.chat_id && other.live(net);
            if !keep {
                other.stop();
            }
            keep
        });
        held.push(ticket);
    }

    /// Runs `step` on the live ticket `id` of this session, after dropping
    /// every dead one.
    pub(super) fn with<T>(
        &self,
        id: &str,
        net: &Arc<Net>,
        step: impl FnOnce(&mut Ticket) -> Option<T>,
    ) -> Option<T> {
        let mut held = self.held();
        held.retain(|ticket| {
            let keep = ticket.live(net);
            if !keep {
                ticket.stop();
            }
            keep
        });
        held.iter_mut()
            .find(|ticket| ticket.id == id)
            .and_then(step)
    }

    /// Ends the request or snapshot `id`, whatever its stage.
    pub(super) fn forget(&self, id: &str) {
        self.held().retain(|ticket| {
            let keep = ticket.id != id;
            if !keep {
                ticket.stop();
            }
            keep
        });
    }

    /// Runs `queue` (the commit's transaction) with the ready snapshot
    /// `handle` of `chat_id`, or `None` when it is gone, cancelled, stale or
    /// another session's, holding the registry for the whole transaction:
    /// a cancel either wins before it and nothing leaves with the card, or
    /// waits until it is done. The handle is spent either way.
    pub(super) fn commit_with<T>(
        &self,
        handle: &str,
        net: &Arc<Net>,
        chat_id: &str,
        queue: impl FnOnce(Option<Ready>) -> T,
    ) -> T {
        let mut held = self.held();
        let at = held.iter().position(|ticket| {
            ticket.id == handle && ticket.live(net) && ticket.chat_id == chat_id
        });
        let ready = at.and_then(|at| match &held[at].stage {
            Stage::Ready(checked) => Some(Ready {
                revision: held[at].revision,
                source: held[at].source.clone(),
                format: held[at].format,
                preview: checked.preview.clone(),
            }),
            _ => None,
        });
        let answer = queue(ready);
        if let Some(at) = at {
            held.remove(at).stop();
        }
        answer
    }

    /// Whether `handle` is a live ready snapshot of `chat_id` now.
    pub(super) fn ready(&self, handle: &str, net: &Arc<Net>, chat_id: &str) -> bool {
        self.held().iter().any(|ticket| {
            ticket.id == handle
                && ticket.live(net)
                && ticket.chat_id == chat_id
                && matches!(ticket.stage, Stage::Ready(_))
        })
    }

    /// Runs one transport poll holding the registry, only while `id` is
    /// still fetching under `cancel` and before its consent deadline.
    /// Every revocation lands wholly before or after each poll; the lock
    /// is released whenever the transport waits.
    pub(super) fn while_fetching(
        &self,
        id: &str,
        cancel: &Arc<Notify>,
        step: &mut dyn FnMut(),
    ) -> bool {
        let held = self.held();
        let live = held.iter().any(|ticket| {
            ticket.id == id
                && Instant::now() < ticket.deadline()
                && matches!(&ticket.stage, Stage::Fetching(current) if Arc::ptr_eq(current, cancel))
        });
        if live {
            step();
        }
        live
    }

    /// Ends every request and snapshot: suspension, teardown or an offer
    /// seen withdrawn. Anything in flight stops; its bytes are dropped.
    pub(crate) fn clear(&self) {
        let mut held = self.held();
        self.epoch.fetch_add(1, Ordering::SeqCst);
        for ticket in held.drain(..) {
            ticket.stop();
        }
    }

    /// The current authority epoch ([`Previews::clear`] moves it).
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }

    /// Records the exact home's answer: a withdrawn offer ends every
    /// request and snapshot now, a fetch in flight included.
    pub(crate) fn record_offer(&self, offered: bool, media: bool) {
        let mut held = self.held();
        self.media.store(media, Ordering::SeqCst);
        if !offered {
            self.epoch.fetch_add(1, Ordering::SeqCst);
            for ticket in held.drain(..) {
                ticket.stop();
            }
        }
    }

    /// Runs `write` (a saved draft's transaction) holding the registry,
    /// then ends every request and snapshot of `chat_id` older than the
    /// revision `stored` reads from its result, before any other step of
    /// theirs can pass a check.
    pub(crate) fn write_then_revoke<T>(
        &self,
        chat_id: &str,
        write: impl FnOnce() -> T,
        stored: impl FnOnce(&T) -> Option<u64>,
    ) -> T {
        let mut held = self.held();
        let written = write();
        if let Some(revision) = stored(&written) {
            held.retain(|ticket| {
                let keep = ticket.chat_id != chat_id || ticket.revision >= revision;
                if !keep {
                    ticket.stop();
                }
                keep
            });
        }
        written
    }

    /// Ends every request and snapshot of `chat_id`, then runs `queue` (a
    /// plain send's transaction) still holding the registry: no fetch of
    /// that chat passes its pre-connect or pre-GET step afterwards.
    pub(crate) fn revoke_then<T>(&self, chat_id: &str, queue: impl FnOnce() -> T) -> T {
        let mut held = self.held();
        held.retain(|ticket| {
            let keep = ticket.chat_id != chat_id;
            if !keep {
                ticket.stop();
            }
            keep
        });
        queue()
    }

    /// Runs `seal` (the final offer check, the local seal and its outbox
    /// write) holding the registry, with the current epoch and recorded
    /// media answer: a withdrawal lands wholly before or after it.
    pub(crate) fn sealing<T>(&self, seal: impl FnOnce(u64, bool) -> T) -> T {
        let _held = self.held();
        seal(self.epoch(), self.media.load(Ordering::SeqCst))
    }

    /// The fetch `cancel` of `id` ended: its snapshot, checked against the
    /// draft it was asked for, becomes a ready handle, or the request ends.
    /// A late result of a request no longer in flight is dropped.
    pub(super) fn finish(
        &self,
        id: &str,
        net: &Arc<Net>,
        cancel: &Arc<Notify>,
        snapshot: Option<LinkPreview>,
        media: bool,
    ) -> GeneratePreview {
        let mut held = self.held();
        let media = media && self.media.load(Ordering::SeqCst);
        let Some(at) = held.iter().position(|ticket| {
            ticket.id == id
                && ticket.live(net)
                && matches!(&ticket.stage, Stage::Fetching(current) if Arc::ptr_eq(current, cancel))
        }) else {
            return GeneratePreview::Expired;
        };
        let ticket = &mut held[at];
        let syntax = snapshot::syntax_of(ticket.format.map(u8::from));
        let Some(checked) =
            snapshot.and_then(|preview| preview.checked(&ticket.source, syntax, media))
        else {
            held.remove(at);
            return GeneratePreview::NoPreview;
        };
        let handle = new_id();
        let card = card_of(&checked);
        ticket.id = handle.clone();
        ticket.since = Instant::now();
        ticket.stage = Stage::Ready(checked);
        GeneratePreview::Ready { handle, card }
    }
}

/// The card the composer and the timeline draw: the checked link's own
/// host, the cleaned words, a validated local JPEG as a `data:` URL.
pub(super) fn card_of(checked: &Checked) -> PreviewCard {
    PreviewCard {
        host: checked.host.clone(),
        title: checked.preview.title.clone(),
        description: checked.preview.description.clone(),
        image: checked
            .preview
            .image
            .as_ref()
            .map(|image| format!("data:image/jpeg;base64,{image}")),
    }
}
