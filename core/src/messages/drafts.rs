//! A person's draft of one chat and its send (docs/guidelines/envelopes.md
//! E1–E3; docs/guidelines/app.md F2, F3; docs/guidelines/text.md T2, T5).
//! Loading, keeping and sending a draft are this account's own: an agent's
//! session gets nothing. A commit queues exactly the saved revision through
//! the gates and the queue a send uses, and spends it in that same
//! transaction: a write that won first makes it a conflict, never a second
//! send, and a repeated commit answers with what the first one queued.

mod revise;

use rusqlite::Connection;

use super::{Draft, queue_person_text_with, quote, render_one, reply_target};
use crate::chats::{Refusal, checked_text, person_text_chat};
use crate::clock::unix_millis;
use crate::content::Envelope;
use crate::engine::{Core, Loaded};
use crate::outcome::{ChatDraft, CommitDraft, DraftMention, Event, LoadDraft, StoreDraft};
use crate::session::Session;
use crate::store::chats::{self, Chat};
use crate::store::drafts::{self, Fields, Saved, Write};
use crate::store::{StoreError, messages};
use crate::text::clean_text;
use crate::text::format::TextFormat;
use unicode_segmentation::UnicodeSegmentation;

/// The most cleaned source a draft keeps: past one message's limit, so
/// nothing a person typed is cut (T2) and a long text can still leave as a
/// document, but not without bound. Only a commit as an ordinary text
/// holds it to `MAX_TEXT_BYTES`.
const MAX_DRAFT_BYTES: usize = 1_048_576;
/// The most source a draft takes as written, before cleaning, so hidden
/// characters cannot make the store hold more than twice the clean bound.
const MAX_DRAFT_RAW_BYTES: usize = 2 * MAX_DRAFT_BYTES;
const MAX_PICKS: usize = 50;
const MAX_ID_BYTES: usize = 128;
const MAX_NAME_BYTES: usize = 256;
/// The most format marks recorded on either side of a pick.
const MAX_MARKS: usize = 4;

impl Core {
    /// This chat's saved draft, its reply read from the live message.
    pub async fn load_draft(&self, chat_id: &str) -> LoadDraft {
        let (guard, loaded) = self.session().await;
        let (Loaded::Ready, Some(session)) = (loaded, guard.as_ref()) else {
            return LoadDraft::Failed;
        };
        let chat = match draft_chat(session, chat_id) {
            Ok(chat) => chat,
            Err(Refusal::NotAllowed) => return LoadDraft::NotAllowed,
            Err(Refusal::NotFound) => return LoadDraft::NotFound,
            Err(_) => return LoadDraft::Failed,
        };
        view(session.store.conn(), &chat).map_or(LoadDraft::Failed, |draft| LoadDraft::Ok { draft })
    }

    /// Replaces the draft at `revision` (0 before the first), or clears it
    /// when `text` holds no words. Nothing is sent, synced or backed up.
    pub async fn store_draft(
        &self,
        chat_id: &str,
        revision: u64,
        text: &str,
        text_format: Option<TextFormat>,
        mentions: &[DraftMention],
        reply_to: Option<&str>,
    ) -> StoreDraft {
        // Refused whole: nothing is cut and the saved draft stays as it is.
        if text.len() > MAX_DRAFT_RAW_BYTES {
            return StoreDraft::TooLong;
        }
        let cleaned = clean_text(text);
        if cleaned.len() > MAX_DRAFT_BYTES {
            return StoreDraft::TooLong;
        }
        if !well_formed(text, mentions, reply_to) {
            return StoreDraft::Invalid;
        }
        let (mut guard, loaded) = self.session().await;
        let (Loaded::Ready, Some(session)) = (loaded, guard.as_mut()) else {
            return StoreDraft::Failed;
        };
        let chat = match draft_chat(session, chat_id) {
            Ok(chat) => chat,
            Err(Refusal::NotAllowed) => return StoreDraft::NotAllowed,
            Err(Refusal::NotFound) => return StoreDraft::NotFound,
            Err(_) => return StoreDraft::Failed,
        };
        let fields = Fields {
            source: text,
            text_format: text_format.map(u8::from),
            mentions,
            reply_to,
        };
        let keep = (!cleaned.is_empty()).then_some(&fields);
        let write = || session.save(|tx| drafts::store(tx, &chat.id, revision, keep));
        #[cfg(feature = "private-link-previews")]
        let written =
            self.inner
                .previews
                .write_then_revoke(chat_id, write, |result| match result {
                    Ok(Write::Stored { revision, .. }) => Some(*revision),
                    _ => None,
                });
        #[cfg(not(feature = "private-link-previews"))]
        let written = {
            let mut write = write;
            write()
        };
        drop(guard);
        match written {
            Ok(Write::Stored { revision, flipped }) => {
                // Only the list's marker changes, never its order or counts.
                if flipped {
                    self.emit(Event::ChatsChanged);
                }
                StoreDraft::Ok { revision }
            }
            Ok(Write::Conflict(revision)) => StoreDraft::Conflict { revision },
            Err(_) => StoreDraft::Failed,
        }
    }

    /// Queues the draft saved at `revision` and spends it, or says why not.
    pub async fn commit_chat_draft(&self, chat_id: &str, revision: u64) -> CommitDraft {
        let (mut guard, loaded) = self.session().await;
        let (Loaded::Ready, Some(session)) = (loaded, guard.as_mut()) else {
            return CommitDraft::Failed;
        };
        let chat = match person_text_chat(session, chat_id) {
            Ok(chat) => chat,
            Err(Refusal::Removed) => return CommitDraft::Removed,
            Err(Refusal::NotAllowed) => return CommitDraft::NotAllowed,
            Err(Refusal::NotFound) => return CommitDraft::NotFound,
            Err(Refusal::Empty | Refusal::TooLong | Refusal::Failed) => {
                return CommitDraft::Failed;
            }
        };
        let me = session.identity;
        let queue = || session.save(|tx| commit(tx, &chat, &me, revision));
        #[cfg(feature = "private-link-previews")]
        let committed = self.inner.previews.revoke_then(chat_id, queue);
        #[cfg(not(feature = "private-link-previews"))]
        let committed = {
            let mut queue = queue;
            queue()
        };
        drop(guard);
        match committed {
            Ok((outcome, sent)) => {
                if sent && let CommitDraft::Queued { message, .. } = &outcome {
                    self.queued_text(chat_id, message);
                }
                outcome
            }
            Err(_) => CommitDraft::Failed,
        }
    }
}

/// A chat this person can open, for their own draft of it.
fn draft_chat(session: &Session, chat_id: &str) -> Result<Chat, Refusal> {
    if session.agent.is_some() {
        return Err(Refusal::NotAllowed);
    }
    match chats::by_id(session.store.conn(), chat_id) {
        Ok(Some(chat)) if chat.group_id.is_some() => Ok(chat),
        Ok(_) => Err(Refusal::NotFound),
        Err(_) => Err(Refusal::Failed),
    }
}

fn view(conn: &Connection, chat: &Chat) -> Result<ChatDraft, StoreError> {
    let Some(saved) = drafts::get(conn, &chat.id)? else {
        return Ok(ChatDraft::default());
    };
    if !saved.live {
        return Ok(ChatDraft {
            revision: saved.revision,
            ..ChatDraft::default()
        });
    }
    // The shared check: a gone, deleted or due target is no reply to show,
    // and the composer is told one was picked.
    let now = unix_millis();
    let reply_to = match saved.reply_to.as_deref() {
        Some(id) if reply_target(conn, &chat.id, id, now)? => {
            quote(conn, chat, &crate::chats::names(conn, chat)?, id, now)?
        }
        _ => None,
    };
    Ok(ChatDraft {
        revision: saved.revision,
        text: saved.source,
        text_format: TextFormat::known(saved.text_format),
        mentions: saved.mentions,
        reply_gone: saved.reply_to.is_some() && reply_to.is_none(),
        reply_to,
    })
}

fn well_formed(text: &str, mentions: &[DraftMention], reply_to: Option<&str>) -> bool {
    if mentions.len() > MAX_PICKS
        || reply_to.is_some_and(|id| !crate::history::valid_message_id(id))
    {
        return false;
    }
    if mentions.is_empty() {
        return true;
    }
    let units = text.encode_utf16().count();
    // Recorded marks are format delimiters only, a few on each side.
    let marks = |side: &str| side.len() <= MAX_MARKS && side.chars().all(|c| "*_`~".contains(c));
    mentions.iter().all(|pick| {
        !pick.id.is_empty()
            && pick.id.len() <= MAX_ID_BYTES
            && !pick.name.is_empty()
            && pick.name.len() <= MAX_NAME_BYTES
            && (pick.start as usize) < units
            && pick
                .marks
                .as_ref()
                .is_none_or(|recorded| marks(&recorded.before) && marks(&recorded.after))
    })
}

/// In one transaction: the saved revision is checked, queued exactly as a
/// send would queue it, and spent. `true` when this call queued it.
fn commit(
    tx: &Connection,
    chat: &Chat,
    me: &[u8; 32],
    revision: u64,
) -> Result<(CommitDraft, bool), StoreError> {
    commit_extended(tx, chat, me, revision, std::convert::identity)
}

/// [`commit`] with `extend` applied to the queued envelope: the private
/// build's sender-approved snapshot (envelopes.md E11) leaves in the very
/// transaction that wins the revision, or not at all.
pub(crate) fn commit_extended(
    tx: &Connection,
    chat: &Chat,
    me: &[u8; 32],
    revision: u64,
    extend: impl FnOnce(Envelope) -> Envelope,
) -> Result<(CommitDraft, bool), StoreError> {
    let Some(saved) = drafts::get(tx, &chat.id)? else {
        let outcome = if revision == 0 {
            CommitDraft::Empty
        } else {
            CommitDraft::Conflict { revision: 0 }
        };
        return Ok((outcome, false));
    };
    if saved.revision != revision {
        return Ok((earlier(tx, chat, me, &saved, revision)?, false));
    }
    if !saved.live {
        return Ok((CommitDraft::Empty, false));
    }
    // A failing check or queue keeps the draft as it is.
    let text = match checked_text(&saved.source) {
        Ok(text) => text,
        Err(Refusal::TooLong) => return Ok((CommitDraft::TooLong, false)),
        Err(_) => return Ok((CommitDraft::Empty, false)),
    };
    let draft = Draft {
        text,
        mentions: picked(&saved.source, &saved.mentions),
        reply_to: saved.reply_to,
    };
    let format = TextFormat::known(saved.text_format);
    let stored = queue_person_text_with(tx, chat, me, draft, format, unix_millis(), extend)?;
    let next =
        drafts::consume(tx, &chat.id, revision, &stored.message.id)?.ok_or(StoreError::Db)?;
    let message = render_one(tx, chat, me, &stored)?;
    Ok((
        CommitDraft::Queued {
            message,
            revision: next,
        },
        true,
    ))
}

/// A revision other than the saved one. The one a commit already spent
/// answers with the message it queued while that is still there and the
/// draft is still the one that commit cleared; once a later write holds
/// the draft, or the message is gone, nothing is reported as sent now.
pub(crate) fn earlier(
    tx: &Connection,
    chat: &Chat,
    me: &[u8; 32],
    saved: &Saved,
    revision: u64,
) -> Result<CommitDraft, StoreError> {
    let current = saved.revision;
    let Some(spent) = saved
        .consumed
        .as_ref()
        .filter(|spent| spent.revision == revision)
    else {
        return Ok(CommitDraft::Conflict { revision: current });
    };
    if spent.cleared != current {
        return Ok(CommitDraft::Conflict { revision: current });
    }
    Ok(
        match messages::visible(tx, &chat.id, &spent.message, unix_millis())?
            .filter(|stored| !stored.message.retracted)
        {
            Some(stored) => CommitDraft::Queued {
                message: render_one(tx, chat, me, &stored)?,
                revision: current,
            },
            None => CommitDraft::Spent { revision: current },
        },
    )
}

/// The picked members whose `@name` still stands where it was picked, by
/// the composer's own rule (app/src/chats/mentions.ts `keepMentions`): the
/// exact marks a formatting command recorded for the pick are stepped over
/// only while they still stand on each side; then it starts the text or
/// follows what JavaScript's `\s` matches, and is not followed by a letter,
/// number, mark or `_`. Membership is checked again when queued.
pub(crate) fn picked(source: &str, picks: &[DraftMention]) -> Vec<String> {
    picks
        .iter()
        .filter(|pick| intact(source, pick))
        .map(|pick| pick.id.clone())
        .collect()
}

fn intact(source: &str, pick: &DraftMention) -> bool {
    let Some(at) = byte_at(source, pick.start as usize) else {
        return false;
    };
    let Some(rest) = source[at..]
        .strip_prefix('@')
        .and_then(|rest| rest.strip_prefix(pick.name.as_str()))
    else {
        return false;
    };
    let (mut before, mut after) = (&source[..at], rest);
    if let Some(marks) = &pick.marks
        && let (Some(inside), Some(outside)) = (
            before.strip_suffix(marks.before.as_str()),
            after.strip_prefix(marks.after.as_str()),
        )
    {
        (before, after) = (inside, outside);
    }
    // JavaScript's `\s`: Unicode white space and U+FEFF, but not U+0085.
    let space = |c: char| c == '\u{FEFF}' || (c.is_whitespace() && c != '\u{85}');
    before.chars().next_back().is_none_or(space)
        && after
            .chars()
            .next()
            .is_none_or(|next| !next.is_alphanumeric() && next != '_' && !combining(next))
}

/// Whether `c` is what `\p{M}` matches: it extends the cluster before it,
/// unlike the joiners and emoji modifiers, which are format and symbols.
fn combining(c: char) -> bool {
    let mut pair = [0; 5];
    pair[0] = b'a';
    let len = 1 + c.encode_utf8(&mut pair[1..]).len();
    !matches!(c, '\u{200C}' | '\u{200D}' | '\u{1F3FB}'..='\u{1F3FF}')
        && std::str::from_utf8(&pair[..len]).is_ok_and(|pair| pair.graphemes(true).nth(1).is_none())
}

/// The byte offset of a UTF-16 offset, when it falls between characters.
fn byte_at(source: &str, utf16: usize) -> Option<usize> {
    let mut units = 0;
    for (at, c) in source.char_indices() {
        if units >= utf16 {
            return (units == utf16).then_some(at);
        }
        units += c.len_utf16();
    }
    (units == utf16).then_some(source.len())
}

#[cfg(test)]
mod tests;
