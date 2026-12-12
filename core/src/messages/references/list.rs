//! Saved and pinned messages a page at a time, each read as it stands now
//! (docs/guidelines/app.md F2, F3, F6; envelopes.md E3). A cursor is a
//! structural keyset position in one list and one scope, checked by shape
//! alone: it says where a page continues and grants nothing, since every
//! row after it is read and checked again, so it carries no seal.

use std::collections::HashMap;

use super::live;
use crate::Core;
use crate::clock::unix_millis;
use crate::codec::{b64url, unb64url};
use crate::member_id;
use crate::outcome::{ReactionActor, Reference, ReferenceKind, References, Sender};
use crate::session::{Failure, Session};
use crate::store::chats;
use crate::store::references::{self, After, List};

/// References are listed a page at a time.
const PAGE: usize = 50;
/// The scope of a list over every chat; never a base64url character.
const ALL: &str = "*";

impl Core {
    /// Up to 50 saved or pinned messages, newest first, each read as it
    /// stands now; one that is gone, retracted or due is not listed, nor is a
    /// chat this person can no longer open. Pins are as this device shows
    /// them, its own sends included. `chat_id` keeps to one chat; `cursor`
    /// is the previous page's `next_cursor` for the same kind and scope.
    pub async fn list_references(
        &self,
        chat_id: Option<&str>,
        kind: ReferenceKind,
        cursor: Option<&str>,
    ) -> References {
        self.with_session(|session| list(session, chat_id, kind, cursor))
            .await
            .unwrap_or(References::Failed)
    }
}

fn list(
    session: &Session,
    chat_id: Option<&str>,
    kind: ReferenceKind,
    cursor: Option<&str>,
) -> Result<References, Failure> {
    if session.agent.is_some() {
        return Ok(References::NotFound);
    }
    let after = match cursor.map(|text| parse_cursor(text, kind, chat_id)) {
        None => None,
        Some(Some(after)) => Some(after),
        Some(None) => return Ok(References::Invalid),
    };
    let conn = session.store.conn();
    let now = unix_millis();
    let mut listed = HashMap::new();
    if let Some(id) = chat_id {
        let Some(chat) = chats::listed_by_id(conn, id, now)? else {
            return Ok(References::NotFound);
        };
        listed.insert(id.to_owned(), Some(chat));
    }
    let list = match kind {
        ReferenceKind::Saved => List::Saved,
        ReferenceKind::Pinned => List::Pinned,
    };
    let me = session.identity;
    let (rows, more) =
        references::page(conn, list, chat_id, after.as_ref(), now, &me, PAGE, |id| {
            if let Some(chat) = listed.get(id) {
                return Ok(chat.is_some());
            }
            let chat = chats::listed_by_id(conn, id, now)?;
            let keep = chat.is_some();
            listed.insert(id.to_owned(), chat);
            Ok(keep)
        })?;
    let mut names = HashMap::new();
    let mut page = Vec::with_capacity(rows.len());
    for row in &rows {
        let chat = listed
            .get(&row.chat_id)
            .and_then(Option::as_ref)
            .ok_or(Failure::State)?;
        let stored = live(conn, &row.chat_id, &row.message_id, now)?.ok_or(Failure::State)?;
        let pinned_by = match row.actor {
            Some(actor) => {
                if !names.contains_key(&row.chat_id) {
                    names.insert(row.chat_id.clone(), crate::chats::names(conn, chat)?);
                }
                let name = names
                    .get(&row.chat_id)
                    .and_then(|names| names.get(&actor).cloned().flatten());
                Some(ReactionActor {
                    sender: Sender {
                        id: member_id(&actor),
                        name,
                        agent: None,
                    },
                    mine: actor == me,
                })
            }
            None => None,
        };
        page.push(Reference {
            chat_id: row.chat_id.clone(),
            message_id: row.message_id.clone(),
            at: row.at,
            message: crate::messages::render_one(conn, chat, &me, &stored)?,
            pinned_by,
        });
    }
    let next_cursor = more
        .then(|| rows.last().map(|row| issue_cursor(kind, chat_id, row)))
        .flatten();
    Ok(References::Ok {
        references: page,
        next_cursor,
    })
}

fn tag(kind: ReferenceKind) -> &'static str {
    match kind {
        ReferenceKind::Saved => "s",
        ReferenceKind::Pinned => "p",
    }
}

fn scope(chat_id: Option<&str>) -> String {
    chat_id.map_or_else(|| ALL.to_owned(), |id| b64url(id.as_bytes()))
}

/// The last listed row's position in its list and scope. Opaque to the
/// webview; it names no more than the ids the page already carried.
pub(super) fn issue_cursor(
    kind: ReferenceKind,
    chat_id: Option<&str>,
    row: &references::Row,
) -> String {
    format!(
        "{}.{}.{}.{}.{}",
        tag(kind),
        scope(chat_id),
        row.at,
        b64url(row.chat_id.as_bytes()),
        b64url(row.message_id.as_bytes())
    )
}

/// A position issued for exactly this list and scope, every part present.
pub(super) fn parse_cursor(
    text: &str,
    kind: ReferenceKind,
    chat_id: Option<&str>,
) -> Option<After> {
    let parts: Vec<&str> = text.split('.').collect();
    let [list, within, at, chat, message] = parts[..] else {
        return None;
    };
    if list != tag(kind)
        || within != scope(chat_id)
        || at.is_empty()
        || !at.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let text = |part: &str| {
        unb64url(part)
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .filter(|text| !text.is_empty())
    };
    Some(After {
        at: at.parse().ok().filter(|at| i64::try_from(*at).is_ok())?,
        chat_id: text(chat)?,
        message_id: text(message)?,
    })
}
