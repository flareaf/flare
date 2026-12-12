//! A person's bounded view of one chat's history and the exact row they saw
//! (ARCHITECTURE.md §1, D10; docs/guidelines/app.md F2, F3, F6;
//! docs/guidelines/envelopes.md E2). Each call holds the session once, so its
//! authorization, target, rows and edges come from one snapshot. Finding a
//! row marks nothing read; only `mark_seen` does, and never past that row.

use rusqlite::Connection;

use super::{MAX_PAGE, PAGE, names, page_messages_at, summary};
use crate::clock::unix_millis;
use crate::engine::{Core, Loaded};
use crate::messages::receipts;
use crate::outcome::{Anchor, MarkRead, Window};
use crate::session::Session;
use crate::store::chats::{self, Chat};
use crate::store::messages::{self, Cursor, Seek, Stored};
use crate::store::{StoreError, reads};

impl Core {
    /// Up to `limit` messages of a chat a person can open (`PAGE` when
    /// absent, at most `MAX_PAGE`), oldest first, placed by `anchor`. A named
    /// message that is missing, retracted or due is `Unavailable`; a chat
    /// this person may not open, or an agent's session, is `NotFound`.
    pub async fn window(&self, chat_id: &str, anchor: Anchor, limit: Option<u32>) -> Window {
        let limit = limit.unwrap_or(PAGE).clamp(1, MAX_PAGE);
        let (guard, loaded) = self.session().await;
        let (Loaded::Ready, Some(session)) = (loaded, guard.as_ref()) else {
            return Window::Failed;
        };
        if session.agent.is_some() {
            return Window::NotFound;
        }
        // One cutoff for the summary, first unread, rows and quotes alike.
        let now = unix_millis();
        let chat = match chats::listed_by_id(session.store.conn(), chat_id, now) {
            Ok(Some(chat)) => chat,
            Ok(None) => return Window::NotFound,
            Err(_) => return Window::Failed,
        };
        match open(session, &chat, anchor, limit, now) {
            Ok(Ok(window)) | Ok(Err(window)) => window,
            Err(_) => Window::Failed,
        }
    }

    /// Reads a chat through the exact message a person saw, never further:
    /// a later arrival stays unread. `cursor` is the one the window returned
    /// with that message; if the row has since moved (an archived row
    /// promoted by a live delivery), gone or fallen due, nothing is written
    /// and the caller observes again. Only a newly covered received message
    /// syncs the position to my other devices or sends a receipt; a missed
    /// call is read here alone.
    pub async fn mark_seen(&self, chat_id: &str, message_id: &str, cursor: &str) -> MarkRead {
        let Some(seen_at) = Cursor::parse(cursor) else {
            return MarkRead::NotFound;
        };
        let (mut guard, loaded) = self.session().await;
        let (Loaded::Ready, Some(session)) = (loaded, guard.as_mut()) else {
            return MarkRead::Failed;
        };
        if session.agent.is_some() {
            return MarkRead::NotFound;
        }
        let now = unix_millis();
        let chat = match chats::listed_by_id(session.store.conn(), chat_id, now) {
            Ok(Some(chat)) => chat,
            Ok(None) => return MarkRead::NotFound,
            Err(_) => return MarkRead::Failed,
        };
        let changed = session.save(
            |tx| match messages::visible_at(tx, chat_id, seen_at, now)? {
                Some(row) if row.message.id == message_id => {
                    read_through(tx, &chat, row.rowid, now, true).map(Some)
                }
                _ => Ok(None),
            },
        );
        drop(guard);
        match changed {
            Ok(None) => MarkRead::NotFound,
            Ok(Some(changed)) => self.settle_read(Ok(changed)),
            Err(failure) => self.settle_read(Err(failure)),
        }
    }
}

/// Moves the local marker to `ceiling` and, for a person, queues own sync and
/// a receipt as the newly covered rows allow. Returns (moved, queued).
pub(super) fn read_through(
    tx: &Connection,
    chat: &Chat,
    ceiling: i64,
    now: u64,
    human: bool,
) -> Result<(bool, bool), StoreError> {
    let seen = reads::through(tx, &chat.id, ceiling, now)?;
    let queued = match seen.advance {
        Some(advance) if human => receipts::after_read(tx, chat, advance)?,
        _ => false,
    };
    Ok((seen.moved, queued))
}

fn open(
    session: &Session,
    chat: &Chat,
    anchor: Anchor,
    limit: u32,
    now: u64,
) -> Result<Result<Window, Window>, StoreError> {
    let conn = session.store.conn();
    let first_unread = chats::first_unread(conn, &chat.id, now)?;
    let seek = match resolve(conn, &chat.id, anchor, first_unread.as_ref(), now)? {
        Ok(seek) => seek,
        Err(refused) => return Ok(Err(refused)),
    };
    let slice = messages::window(conn, &chat.id, seek, limit, now)?;
    let tail = messages::tail(conn, &chat.id)?;
    let names = names(conn, chat)?;
    let mut rendered = page_messages_at(session, chat, &slice.rows, &names, now)?;
    receipts::state_of(conn, chat, &session.identity, &mut rendered)?;
    let Ok(summary) = summary(session, chat) else {
        return Ok(Err(Window::Failed));
    };
    Ok(Ok(Window::Ok {
        chat: summary,
        messages: rendered,
        older: slice.older.map(Cursor::text),
        newer: slice.newer.map(Cursor::text),
        first_unread_id: first_unread.map(|row| row.message.id),
        tail_cursor: tail.map(Cursor::text),
    }))
}

/// An exact id in this chat, never a time or the nearest text. Any stored id
/// is addressable by equality, as the receive path stores it, so no unread
/// row is beyond reach. A cursor that does not parse fails rather than
/// falling back to the newest rows.
fn resolve(
    conn: &Connection,
    chat_id: &str,
    anchor: Anchor,
    first_unread: Option<&Stored>,
    now: u64,
) -> Result<Result<Seek, Window>, StoreError> {
    let cursor = |text: &str| Cursor::parse(text).ok_or(Window::Failed);
    Ok(match anchor {
        Anchor::Latest => Ok(Seek::Latest),
        Anchor::FirstUnread => Ok(first_unread.cloned().map_or(Seek::Latest, Seek::Around)),
        Anchor::Around { message_id } => messages::visible(conn, chat_id, &message_id, now)?
            .filter(|row| !row.message.retracted)
            .map(Seek::Around)
            .ok_or(Window::Unavailable),
        Anchor::Before { cursor: text } => cursor(&text).map(Seek::Before),
        Anchor::After { cursor: text } => cursor(&text).map(Seek::After),
    })
}
