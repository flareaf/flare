//! Sender-approved encrypted link previews, compiled only into the private
//! build (docs/guidelines/release.md R9; docs/guidelines/envelopes.md E1,
//! E2, E11; docs/guidelines/app.md F2, F3; docs/guidelines/text.md T1, T4).
//!
//! A person picks one link of their draft. `prepare_link_preview` checks it
//! without any network access and answers with an opaque request id and
//! what would be contacted. `generate_link_preview` has the host ask its
//! person natively for that exact origin and path, then checks the session,
//! the chat and the cell's fresh offer again before the one request. A
//! ready snapshot is another opaque handle, bound to this session, chat and
//! exact draft text, which only the draft's own commit spends, once.
//! Requests and snapshots live in memory only: a minute unconfirmed, ten
//! minutes unsent, one per chat, and never past the session that made them.
//! No lock spans an await; transport polls and local sealing serialize
//! with revocation under the registry.

mod commit;
mod display;
mod fetch;
mod html;
mod jpeg;
mod outcome;
mod policy;
mod public;
pub(crate) mod seal;
pub(crate) mod snapshot;
#[cfg(test)]
mod tests;
mod tickets;

use std::sync::Arc;

use rusqlite::Connection;
use tokio::sync::Notify;
use tokio::time::Instant;

pub(crate) use commit::keep;
pub(crate) use display::drawn;
pub use fetch::{BoxFuture, Io, Network};
pub use outcome::{
    CancelPreview, GeneratePreview, MessageCard, PreparePreview, PreviewCard, PreviewCards,
    PreviewCommit, PreviewRefusal, WebDisplay, WebPreviewDisplay,
};
pub use public::PublicNetwork;
pub(crate) use tickets::Previews;

use crate::chats::{Refusal, checked_text, composer, person_text_chat};
use crate::codec::new_id;
use crate::engine::{Core, Loaded};
use crate::outcome::Composer;
use crate::session::{Failure, Net, Session};
use crate::store::StoreError;
use crate::store::chats::Chat;
use crate::text::format::TextFormat;
use crate::text::links::scan_links;
use tickets::{Stage, Ticket};

/// What the host shows its person before the one request: the ASCII
/// origin and the exact address, path included.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Consent {
    pub origin: String,
    pub destination: String,
}

/// Why a chat takes no preview now.
enum Gate {
    NotAllowed,
    NotFound,
    /// The saved draft is no longer the one the link was chosen in.
    Stale,
    Failed,
}

/// The saved draft a request is bound to: its revision, cleaned words and
/// grammar.
struct Binding<'a> {
    revision: u64,
    source: &'a str,
    format: Option<TextFormat>,
}

/// Whether a person's text may take a preview in `chat` now: its composer
/// open and no safety-number or agent-consent hold (the holds a chat
/// summary shows). A held room still takes the text, never the card.
pub(crate) fn unheld(session: &Session, chat: &Chat) -> Result<bool, Failure> {
    Ok(matches!(composer(chat), Composer::Open)
        && crate::handles::gate::waiting(session, chat)?.is_empty()
        && crate::agents::consent_gate::waiting(session, chat)?.is_empty())
}

/// Whether the draft saved for `chat_id` is still exactly `binding`.
fn draft_holds(conn: &Connection, chat_id: &str, binding: &Binding) -> Result<bool, StoreError> {
    Ok(
        crate::store::drafts::get(conn, chat_id)?.is_some_and(|saved| {
            saved.live
                && saved.revision == binding.revision
                && TextFormat::known(saved.text_format) == binding.format
                && checked_text(&saved.source).is_ok_and(|text| text == binding.source)
        }),
    )
}

impl Core {
    /// Checks the link at `occurrence` of `text`, the draft saved at
    /// `revision`, for one preview request. Nothing is resolved, fetched or
    /// stored.
    pub async fn prepare_link_preview(
        &self,
        chat_id: &str,
        text: &str,
        text_format: Option<TextFormat>,
        revision: u64,
        occurrence: u32,
    ) -> PreparePreview {
        if !self.cached_server_info().link_previews() {
            return PreparePreview::Unavailable;
        }
        let Ok(source) = checked_text(text) else {
            return PreparePreview::Stale;
        };
        let syntax = snapshot::syntax_of(text_format.map(u8::from));
        let links = scan_links(&source, syntax);
        let Some(link) = links.iter().find(|link| link.index == occurrence) else {
            return PreparePreview::Stale;
        };
        let Ok(target) = policy::eligible(link.destination) else {
            return PreparePreview::Ineligible;
        };
        let destination = link.destination.to_owned();
        drop(links);
        let binding = Binding {
            revision,
            source: &source,
            format: text_format,
        };
        let request_id = new_id();
        let (origin, url) = (target.origin(), target.url());
        // Registered in the same session critical section as the draft
        // check, so a later draft write always finds it (and revokes it).
        let registered = self
            .preview_gate(chat_id, &binding, |session| {
                // The cell this account uses is never a site to preview.
                if session
                    .net
                    .client
                    .cell()
                    .host
                    .eq_ignore_ascii_case(&target.host)
                {
                    return false;
                }
                self.inner.previews.start(
                    Ticket {
                        id: request_id.clone(),
                        net: Arc::downgrade(&session.net),
                        chat_id: chat_id.to_owned(),
                        revision,
                        source: source.clone(),
                        format: text_format,
                        occurrence,
                        destination,
                        target,
                        since: Instant::now(),
                        stage: Stage::Prepared,
                    },
                    &session.net,
                );
                true
            })
            .await;
        match registered {
            Ok((_, true)) => {}
            Ok((_, false)) => return PreparePreview::Ineligible,
            Err(Gate::NotAllowed) => return PreparePreview::NotAllowed,
            Err(Gate::NotFound) => return PreparePreview::NotFound,
            Err(Gate::Stale) => return PreparePreview::Stale,
            Err(Gate::Failed) => return PreparePreview::Failed,
        }
        PreparePreview::Ok {
            request_id,
            origin,
            destination: url,
        }
    }

    /// The one request `request_id` names, after `confirm` (the host's own
    /// native question, never the webview's) answers yes. The session, the
    /// chat's holds, the saved draft and the cell's fresh offer are checked
    /// again after the answer and before any lookup, the holds and draft
    /// once more after that refresh. Suspension, teardown, a withdrawn offer
    /// or a cancel ends the request before it connects or sends its GET, and
    /// a late result is dropped.
    pub async fn generate_link_preview<C, F>(
        &self,
        request_id: &str,
        network: &dyn Network,
        confirm: C,
    ) -> GeneratePreview
    where
        C: FnOnce(Consent) -> F,
        F: Future<Output = bool>,
    {
        let Some(net) = self.session_net().await else {
            return GeneratePreview::Expired;
        };
        let asked = self.inner.previews.with(request_id, &net, |ticket| {
            matches!(ticket.stage, Stage::Prepared).then(|| {
                ticket.stage = Stage::Confirming;
                let consent = Consent {
                    origin: ticket.target.origin(),
                    destination: ticket.target.url(),
                };
                let bound = (ticket.revision, ticket.source.clone(), ticket.format);
                (consent, ticket.chat_id.clone(), bound)
            })
        });
        let Some((consent, chat_id, (revision, source, format))) = asked else {
            return GeneratePreview::Expired;
        };
        let binding = Binding {
            revision,
            source: &source,
            format,
        };
        let asked = Arc::downgrade(&net);
        drop(net);
        if !confirm(consent).await {
            self.inner.previews.forget(request_id);
            return GeneratePreview::Declined;
        }
        let mut net = None;
        for refreshed in [false, true] {
            if refreshed && !self.link_previews_fresh().await {
                self.inner.previews.forget(request_id);
                return GeneratePreview::Unavailable;
            }
            match (
                self.preview_gate(&chat_id, &binding, |_| ()).await,
                asked.upgrade(),
            ) {
                (Ok((current, ())), Some(owner)) if Arc::ptr_eq(&current, &owner) => {
                    net = Some(current);
                }
                (Err(Gate::NotAllowed | Gate::Stale), Some(_)) => {
                    self.inner.previews.forget(request_id);
                    return GeneratePreview::Unavailable;
                }
                _ => {
                    self.inner.previews.forget(request_id);
                    return GeneratePreview::Expired;
                }
            }
        }
        let Some(net) = net else {
            return GeneratePreview::Expired;
        };
        let cancel = Arc::new(Notify::new());
        let started = self.inner.previews.with(request_id, &net, |ticket| {
            matches!(ticket.stage, Stage::Confirming).then(|| {
                ticket.stage = Stage::Fetching(Arc::clone(&cancel));
                (
                    ticket.target.clone(),
                    ticket.destination.clone(),
                    ticket.occurrence,
                    ticket.deadline(),
                )
            })
        });
        let Some((target, destination, occurrence, deadline)) = started else {
            return GeneratePreview::Expired;
        };
        // The session is not held while the site answers. Every revocation
        // (Cancel, a draft write or send, a withdrawn offer, suspension,
        // teardown or another account) removes the ticket and wakes
        // `cancel`, which this request races through the lookup, the
        // connection, the GET and the body.
        drop(net);
        let paused = self.inner.lifecycle.subscribe();
        let mut suspension = self.inner.lifecycle.subscribe();
        let live = |step: &mut dyn FnMut()| {
            !*paused.borrow()
                && self.preview_authority()
                && self
                    .inner
                    .previews
                    .while_fetching(request_id, &cancel, step)
        };
        let page = tokio::select! {
            biased;
            () = cancel.notified() => return GeneratePreview::Expired,
            _ = suspension.wait_for(|paused| *paused) => {
                self.inner.previews.clear();
                return GeneratePreview::Expired;
            }
            page = fetch::fetch(network, &target, deadline, &live) => page.ok(),
        };
        // The media offer as it stands now, not when the request began.
        let media = self.cached_server_info().media();
        let snapshot =
            page.and_then(|page| snapshot::from_page(&page.0, &destination, occurrence, media));
        // Publish while holding the current session, so verified access
        // loss or teardown cannot slip between its check and publication.
        self.with_session(|session| {
            if session.net.access_lost() || *paused.borrow() || !self.preview_authority() {
                self.inner.previews.forget(request_id);
                return Ok(GeneratePreview::Expired);
            }
            Ok(self
                .inner
                .previews
                .finish(request_id, &session.net, &cancel, snapshot, media))
        })
        .await
        .unwrap_or(GeneratePreview::Expired)
    }

    /// Whether native authority for previews holds right now: this build's
    /// cell offer as last recorded, and no account erasure under way.
    fn preview_authority(&self) -> bool {
        self.cached_server_info().link_previews()
            && !self.inner.erasure.paused()
            && !self.inner.erasure.pending()
    }

    /// Forgets a request or a ready snapshot; anything in flight ends. A
    /// commit already holding the snapshot finishes first (`commit_with`).
    pub async fn cancel_link_preview(&self, request_id: &str) -> CancelPreview {
        self.inner.previews.forget(request_id);
        CancelPreview::Ok
    }

    /// The loaded session's network, unless its device access was lost.
    async fn session_net(&self) -> Option<Arc<Net>> {
        let (guard, loaded) = self.session().await;
        match (loaded, guard.as_ref()) {
            (Loaded::Ready, Some(session)) if !session.net.access_lost() => {
                Some(Arc::clone(&session.net))
            }
            _ => None,
        }
    }

    /// The loaded person's session, when its access holds, `chat_id` takes
    /// a preview now ([`unheld`]) and its saved draft is still `binding`;
    /// `hold` runs in the same critical section.
    async fn preview_gate<T>(
        &self,
        chat_id: &str,
        binding: &Binding<'_>,
        hold: impl FnOnce(&Session) -> T,
    ) -> Result<(Arc<Net>, T), Gate> {
        let (guard, loaded) = self.session().await;
        let (Loaded::Ready, Some(session)) = (loaded, guard.as_ref()) else {
            return Err(Gate::Failed);
        };
        if session.net.access_lost() {
            return Err(Gate::Failed);
        }
        let chat = match person_text_chat(session, chat_id) {
            Ok(chat) => chat,
            Err(Refusal::NotAllowed | Refusal::Removed) => return Err(Gate::NotAllowed),
            Err(Refusal::NotFound) => return Err(Gate::NotFound),
            Err(Refusal::Empty | Refusal::TooLong | Refusal::Failed) => return Err(Gate::Failed),
        };
        match unheld(session, &chat) {
            Ok(true) => {}
            Ok(false) => return Err(Gate::NotAllowed),
            Err(_) => return Err(Gate::Failed),
        }
        match draft_holds(session.store.conn(), &chat.id, binding) {
            Ok(true) => Ok((Arc::clone(&session.net), hold(session))),
            Ok(false) => Err(Gate::Stale),
            Err(_) => Err(Gate::Failed),
        }
    }
}
