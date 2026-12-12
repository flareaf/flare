//! A ready snapshot leaving with its draft's one commit, readers' cards
//! from what their device accepted (the fence before first sealing is in
//! `seal.rs`), withheld without their words or image where this device
//! hides them (docs/guidelines/release.md R9; envelopes.md E1, E2, E11;
//! docs/guidelines/delivery.md D15–D17; docs/guidelines/app.md F3). No path
//! here contacts a site.

use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension, params};

use super::outcome::{MessageCard, PreviewCards, PreviewCommit, PreviewRefusal, WebDisplay};
use super::snapshot::{self, Checked, LinkPreview};
use super::tickets::{Ready, card_of};
use crate::chats::{Refusal, checked_text, person_text_chat};
use crate::clock::unix_millis;
use crate::engine::{Core, Loaded};
use crate::messages::drafts;
use crate::outcome::{CardKind, CommitDraft};
use crate::store::{StoreError, card_display, chats::Chat, messages};
use crate::text::format::TextFormat;

/// The most messages one card read looks at.
const MAX_CARDS: usize = 200;

impl Core {
    /// Sends the draft saved at `revision` with the ready snapshot
    /// `handle`, in the one transaction that spends that revision. The
    /// handle stays cancellable until that transaction holds it: a cancel
    /// that wins first, a handle that is gone, stale, bound to another
    /// revision, chat or session, a held room or a withdrawn offer sends
    /// nothing and keeps the draft (`preview_unavailable`); a revision
    /// another write or send already won answers as a commit does.
    pub async fn commit_draft_preview(
        &self,
        chat_id: &str,
        revision: u64,
        handle: &str,
    ) -> PreviewCommit {
        let Some(net) = self.session_net().await else {
            return PreviewCommit::Draft(CommitDraft::Failed);
        };
        // The fresh offer, read before the session is taken.
        let offered =
            self.inner.previews.ready(handle, &net, chat_id) && self.link_previews_fresh().await;
        let (mut guard, loaded) = self.session().await;
        let (Loaded::Ready, Some(session)) = (loaded, guard.as_mut()) else {
            return PreviewCommit::Draft(CommitDraft::Failed);
        };
        if !Arc::ptr_eq(&session.net, &net) {
            return PreviewCommit::Draft(CommitDraft::Failed);
        }
        let chat = match person_text_chat(session, chat_id) {
            Ok(chat) => chat,
            Err(Refusal::Removed) => return PreviewCommit::Draft(CommitDraft::Removed),
            Err(Refusal::NotAllowed) => return PreviewCommit::Draft(CommitDraft::NotAllowed),
            Err(Refusal::NotFound) => return PreviewCommit::Draft(CommitDraft::NotFound),
            Err(Refusal::Empty | Refusal::TooLong | Refusal::Failed) => {
                return PreviewCommit::Draft(CommitDraft::Failed);
            }
        };
        // Checked after the awaited refresh: a held room never takes it.
        let Ok(unheld) = super::unheld(session, &chat) else {
            return PreviewCommit::Draft(CommitDraft::Failed);
        };
        let me = session.identity;
        let committed = self
            .inner
            .previews
            .commit_with(handle, &net, chat_id, |ready| {
                let ready = ready.filter(|ready| offered && unheld && ready.revision == revision);
                session.save(|tx| commit(tx, &chat, &me, revision, ready))
            });
        drop(guard);
        match committed {
            Ok((outcome, sent)) => {
                if sent && let PreviewCommit::Draft(CommitDraft::Queued { message, .. }) = &outcome
                {
                    self.queued_text(chat_id, message);
                }
                outcome
            }
            Err(_) => PreviewCommit::Draft(CommitDraft::Failed),
        }
    }

    /// The accepted snapshots of `message_ids` in `chat_id` that are still
    /// visible: not due, not deleted, text only. While this build's cell
    /// offers no previews there are none; with media off, no image; one this
    /// device hides, or all while its switch is off, without words or image.
    pub async fn link_preview_cards(&self, chat_id: &str, message_ids: &[String]) -> PreviewCards {
        let (guard, loaded) = self.session().await;
        let (Loaded::Ready, Some(session)) = (loaded, guard.as_ref()) else {
            return PreviewCards::Failed;
        };
        if session.agent.is_some() {
            return PreviewCards::Failed;
        }
        // The session first, then the home's cached offer held unchanged
        // through the read: nothing drawn after a withdrawal lands.
        self.with_home_offer(session.net.client.cell(), |info| {
            if !info.link_previews() {
                return PreviewCards::Ok { cards: Vec::new() };
            }
            cards(session.store.conn(), chat_id, message_ids, info.media())
                .map_or(PreviewCards::Failed, |cards| PreviewCards::Ok { cards })
        })
    }
}

/// In the commit's transaction: the saved revision is the one asked for,
/// still holds the exact words and grammar the snapshot was made from, and
/// leaves with it; otherwise the commit answers as an ordinary one would
/// without queueing, or the snapshot is refused and nothing is queued.
fn commit(
    tx: &Connection,
    chat: &Chat,
    me: &[u8; 32],
    revision: u64,
    ready: Option<Ready>,
) -> Result<(PreviewCommit, bool), StoreError> {
    let current = crate::store::drafts::get(tx, &chat.id)?
        .filter(|saved| saved.revision == revision && saved.live);
    let Some(saved) = current else {
        // Spent, replaced or empty: the ordinary answer, which never
        // queues for a revision that is not the saved live one.
        let (outcome, sent) = drafts::commit_extended(tx, chat, me, revision, |envelope| envelope)?;
        return Ok((PreviewCommit::Draft(outcome), sent));
    };
    let unavailable = || {
        Ok((
            PreviewCommit::Preview(PreviewRefusal::PreviewUnavailable),
            false,
        ))
    };
    let Some(ready) = ready else {
        return unavailable();
    };
    let same = checked_text(&saved.source).is_ok_and(|text| text == ready.source)
        && TextFormat::known(saved.text_format) == ready.format;
    if !same {
        return unavailable();
    }
    let preview = ready.preview;
    let (outcome, sent) = drafts::commit_extended(tx, chat, me, revision, move |envelope| {
        envelope.with_link_preview(preview)
    })?;
    Ok((PreviewCommit::Draft(outcome), sent))
}

fn cards(
    conn: &Connection,
    chat_id: &str,
    message_ids: &[String],
    media: bool,
) -> Result<Vec<MessageCard>, StoreError> {
    let now = unix_millis();
    // The same listed-chat gate a message window uses.
    if crate::store::chats::listed_by_id(conn, chat_id, now)?.is_none() {
        return Ok(Vec::new());
    }
    let shown = card_display::web_shown(conn)?;
    let mut cards = Vec::new();
    for id in message_ids.iter().take(MAX_CARDS) {
        let Some(checked) = checked(conn, chat_id, id, now, media)? else {
            continue;
        };
        let display = if !shown {
            WebDisplay::Off
        } else {
            match card_display::detail(conn, chat_id, id, CardKind::Web)? {
                Some(detail) if detail.compact => WebDisplay::Hidden {
                    revision: detail.revision,
                },
                Some(detail) => WebDisplay::Shown {
                    card: card_of(&checked),
                    revision: detail.revision,
                },
                None => continue,
            }
        };
        cards.push(MessageCard {
            message_id: id.clone(),
            display,
        });
    }
    Ok(cards)
}

/// The snapshot of message `id` that still holds against its visible text:
/// not due, not deleted, a text with no files or contact card.
pub(super) fn checked(
    conn: &Connection,
    chat_id: &str,
    id: &str,
    now: u64,
    media: bool,
) -> Result<Option<Checked>, StoreError> {
    if !crate::history::valid_message_id(id) {
        return Ok(None);
    }
    let Some(stored) = messages::visible(conn, chat_id, id, now)? else {
        return Ok(None);
    };
    let row = &stored.message;
    if row.retracted || row.system.is_some() || stored.has_attachments || stored.has_card {
        return Ok(None);
    }
    let Some(bytes) = column(conn, chat_id, id)? else {
        return Ok(None);
    };
    let syntax = snapshot::syntax_of(stored.text_format);
    Ok(LinkPreview::from_column(&bytes)
        .and_then(|preview| preview.checked(&row.text, syntax, media)))
}

fn column(conn: &Connection, chat_id: &str, id: &str) -> Result<Option<Vec<u8>>, StoreError> {
    Ok(conn
        .prepare_cached("SELECT link_preview FROM messages WHERE chat_id = ?1 AND id = ?2")?
        .query_row([chat_id, id], |row| row.get::<_, Option<Vec<u8>>>(0))
        .optional()?
        .flatten())
}

/// Stores a queued or received text's accepted snapshot with its row, in
/// the caller's transaction (E2: inside SQLCipher, nowhere else).
pub(crate) fn keep(
    tx: &Connection,
    chat_id: &str,
    id: &str,
    preview: Option<&LinkPreview>,
) -> Result<(), StoreError> {
    let Some(bytes) = preview.and_then(LinkPreview::to_column) else {
        return Ok(());
    };
    tx.prepare_cached("UPDATE messages SET link_preview = ?3 WHERE chat_id = ?1 AND id = ?2")?
        .execute(params![chat_id, id, bytes])?;
    Ok(())
}
