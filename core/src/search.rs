//! Search the encrypted store only; the cell has no plaintext to search
//! (ARCHITECTURE.md §1, D12; wireframe 9.7; envelopes.md E2; text.md T3).

use rusqlite::{Connection, params};
use serde::Serialize;

use crate::Core;
use crate::clock::unix_millis;
use crate::member_id;
use crate::outcome::{ChatSummary, Sender};
use crate::session::{Failure, Session};
use crate::store::messages::Cursor;
use crate::store::{StoreError, chats, sql_uint};

mod options;

use options::{Scope, bind_sender, checked};
pub use options::{SearchOptions, SearchSender};

const MAX_TERMS: usize = 8;
const MAX_QUERY_BYTES: usize = 128;
const MAX_CHATS: usize = 5;
const PAGE: u32 = 50;
const MAX_PAGE: u32 = 100;
/// FTS candidates one call examines for a member the roster does not know,
/// whose id can only be matched row by row: the work per call stays fixed
/// however common the words and however rare the author.
const AUTHOR_BUDGET: usize = 1000;
const OPEN_HIT: u8 = 2;
const CLOSE_HIT: u8 = 3;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum SearchPage {
    Ok {
        /// Matching rooms, only on the first page of an unscoped search.
        chats: Vec<ChatSummary>,
        messages: Vec<SearchHit>,
        /// Present only when more matching messages are older than this page.
        next_cursor: Option<String>,
    },
    /// An inverted date range, a malformed cursor or member id.
    Invalid,
    /// The chat to search in is not one this person can open.
    NotFound,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchHit {
    pub chat_id: String,
    pub chat_name: Option<String>,
    pub message_id: String,
    pub sender: Option<Sender>,
    pub mine: bool,
    pub agent: bool,
    pub at: u64,
    pub segments: Vec<Segment>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Segment {
    pub text: String,
    pub hit: bool,
}

impl Core {
    /// One page of matching messages, newest arrival first, from a person's
    /// session only. Finding a message marks nothing read.
    pub async fn search_page(&self, raw: &str, options: SearchOptions) -> SearchPage {
        let raw = raw.trim();
        let first_global = options.chat_id.is_none()
            && options.sender.is_none()
            && options.from_ms.is_none()
            && options.until_ms.is_none()
            && options.before.is_none();
        let Some(mut scope) = checked(&options) else {
            return SearchPage::Invalid;
        };
        let query = fts_query(raw);
        self.with_session(|session| {
            if session.agent.is_some() {
                return Err(Failure::Policy);
            }
            let conn = session.store.conn();
            let now = unix_millis();
            if let Some(id) = scope.chat_id
                && chats::listed_by_id(conn, id, now)?.is_none()
            {
                return Ok(SearchPage::NotFound);
            }
            let empty = SearchPage::Ok {
                chats: Vec::new(),
                messages: Vec::new(),
                next_cursor: None,
            };
            let Some(query) = query else {
                return Ok(empty);
            };
            bind_sender(conn, &mut scope, options.sender.as_ref())?;
            let (messages, next) = hits(conn, &query, &scope, now)?;
            let chats = if first_global {
                rooms(session, raw, &messages)?
            } else {
                Vec::new()
            };
            Ok(SearchPage::Ok {
                chats,
                messages,
                next_cursor: next.map(Cursor::text),
            })
        })
        .await
        .unwrap_or(SearchPage::Failed)
    }
}

/// Rooms named like the query, then rooms with hits, at most five.
fn rooms(session: &Session, raw: &str, hits: &[SearchHit]) -> Result<Vec<ChatSummary>, Failure> {
    let conn = session.store.conn();
    let names = named_chats(conn, &raw[..raw.floor_char_boundary(MAX_QUERY_BYTES)])?;
    let mut seen = [None; MAX_CHATS];
    let mut results = Vec::new();
    for id in names
        .iter()
        .map(String::as_str)
        .chain(hits.iter().map(|hit| hit.chat_id.as_str()))
    {
        if results.len() == MAX_CHATS {
            break;
        }
        if !seen.contains(&Some(id))
            && let Some(chat) = chats::by_id(conn, id)?
        {
            seen[results.len()] = Some(id);
            results.push(crate::chats::summary(session, &chat)?);
        }
    }
    Ok(results)
}

/// No operator from the input reaches the FTS parser unquoted.
pub(crate) fn fts_query(raw: &str) -> Option<String> {
    let mut result = String::new();
    let mut bytes = 0;
    for word in raw.split_whitespace().take(MAX_TERMS) {
        bytes += word.len() + usize::from(!result.is_empty());
        if bytes > MAX_QUERY_BYTES {
            break;
        }
        if !result.is_empty() {
            result.push_str(" AND ");
        }
        result.push('"');
        for ch in word.chars() {
            if ch.is_control() {
                continue;
            }
            if ch == '"' {
                result.push('"');
            }
            result.push(ch);
        }
        result.push_str("\"*");
    }
    (!result.is_empty()).then_some(result)
}

fn named_chats(conn: &Connection, query: &str) -> Result<Vec<String>, StoreError> {
    let query = query.to_lowercase();
    let mut select = conn.prepare_cached(
        "SELECT c.id, coalesce(c.name, p.name, c.name_from_invite)
         FROM chats c LEFT JOIN contacts p ON p.identity = c.peer_identity
         WHERE c.group_id IS NOT NULL AND c.state != 'superseded' AND c.kind != 'own'
           AND (c.kind != 'agent' OR EXISTS (SELECT 1 FROM members WHERE chat_id = c.id AND kind = 'agent'))
           AND coalesce(c.name, p.name, c.name_from_invite) IS NOT NULL
         ORDER BY c.updated_at DESC, c.id",
    )?;
    let mut rows = select.query([])?;
    let mut matched = Vec::new();
    while let Some(row) = rows.next()? {
        let cell = row.get_ref(1)?;
        let Ok(name) = cell.as_str() else {
            continue;
        };
        let matches = if name.is_ascii() {
            name.as_bytes()
                .windows(query.len())
                .any(|word| word.eq_ignore_ascii_case(query.as_bytes()))
        } else {
            name.to_lowercase().contains(&query)
        };
        if matches {
            matched.push(row.get(0)?);
            if matched.len() == MAX_CHATS {
                break;
            }
        }
    }
    Ok(matched)
}

/// The matching rows of one page, newest arrival first. `?9` bounds how
/// many rows SQLite returns; `?10` narrows to one candidate.
macro_rules! hits {
    ($columns:expr, $tail:literal) => {
        concat!(
            "SELECT ",
            $columns,
            "
    FROM messages_fts JOIN messages m ON m.rowid = messages_fts.rowid
    JOIN chats c ON c.id = m.chat_id
    LEFT JOIN contacts p ON p.identity = c.peer_identity
    LEFT JOIN members author ON author.chat_id = m.chat_id AND author.identity = m.sender
    WHERE messages_fts MATCH ?1 AND m.system IS NULL AND m.retracted = 0
      AND (m.expires_at IS NULL OR m.expires_at > ?2)
      AND c.group_id IS NOT NULL AND c.state != 'superseded' AND c.kind != 'own'
      AND (c.kind != 'agent' OR EXISTS (SELECT 1 FROM members WHERE chat_id = c.id AND kind = 'agent'))
      AND (?3 IS NULL OR m.chat_id = ?3) AND (?4 IS NULL OR m.mine = ?4)
      AND (?5 IS NULL OR m.sender = ?5) AND (?6 IS NULL OR m.at >= ?6)
      AND (?7 IS NULL OR m.at < ?7) AND (?8 IS NULL OR m.rowid < ?8)",
            $tail,
            "
    ORDER BY m.rowid DESC LIMIT ?9"
        )
    };
}

macro_rules! hit_columns {
    () => {
        "m.chat_id, coalesce(c.name, p.name, c.name_from_invite), m.id, m.mine,
        m.sender, CASE WHEN c.kind = 'person' AND author.kind IS NOT 'agent'
                       THEN coalesce(p.name, c.name, c.name_from_invite, author.name)
                       ELSE author.name END,
        NOT m.mine AND (c.kind = 'agent' OR coalesce(author.kind = 'agent', 0)), m.at,
        snippet(messages_fts, 0, char(2), char(3), '…', 12), m.rowid"
    };
}

const HITS: &str = hits!(hit_columns!(), "");
/// Only the keyset position and author: no snippet for a row that may not match.
const CANDIDATES: &str = hits!("m.rowid, m.sender", "");
const HIT_AT: &str = hits!(hit_columns!(), " AND m.rowid = ?10");

/// One page of hits and, only when another matching row follows it, the
/// cursor of the last hit on this page. A member the roster does not know is
/// matched on at most `AUTHOR_BUDGET` candidates per call; when they run out
/// first, the cursor is the last candidate examined, so the next call
/// continues after it without skipping or repeating one.
fn hits(
    conn: &Connection,
    query: &str,
    scope: &Scope<'_>,
    now: u64,
) -> Result<(Vec<SearchHit>, Option<Cursor>), StoreError> {
    let now = sql_uint(now)?;
    let before = scope.before.map(Cursor::position);
    macro_rules! bound {
        ($($extra:expr),*) => {
            params![
                query, now, scope.chat_id, scope.mine, scope.sender, scope.from, scope.until,
                before, $($extra),*
            ]
        };
    }
    let page = scope.limit as usize;
    let mut results = Vec::new();
    let mut last = None;
    let Some(author) = scope.author else {
        let mut select = conn.prepare_cached(HITS)?;
        let mut rows = select.query(bound!(i64::from(scope.limit) + 1))?;
        while let Some(row) = rows.next()? {
            let Some((hit, at)) = hit(row)? else {
                continue;
            };
            if results.len() == page {
                return Ok((results, last));
            }
            results.push(hit);
            last = Some(at);
        }
        return Ok((results, None));
    };
    let mut candidates = conn.prepare_cached(CANDIDATES)?;
    let mut rows = candidates.query(bound!(AUTHOR_BUDGET as i64))?;
    let (mut examined, mut last_examined) = (0, None);
    while let Some(row) = rows.next()? {
        let rowid: i64 = row.get(0)?;
        (examined, last_examined) = (examined + 1, Some(rowid));
        let by_author = row
            .get::<_, Option<[u8; 32]>>(1)?
            .is_some_and(|key| member_id(&key) == author);
        if !by_author {
            continue;
        }
        if results.len() == page {
            return Ok((results, last));
        }
        let mut one = conn.prepare_cached(HIT_AT)?;
        if let Some((hit, at)) = one
            .query(bound!(1, rowid))?
            .next()?
            .map(hit)
            .transpose()?
            .flatten()
        {
            results.push(hit);
            last = Some(at);
        }
    }
    let spent = examined == AUTHOR_BUDGET;
    Ok((results, last_examined.filter(|_| spent).map(Cursor::at)))
}

/// A hit row's projection and keyset position; `None` when its snippet is not text.
fn hit(row: &rusqlite::Row<'_>) -> Result<Option<(SearchHit, Cursor)>, StoreError> {
    let snippet = row.get_ref(8)?;
    let Ok(snippet) = snippet.as_str() else {
        return Ok(None);
    };
    let sender = match row.get::<_, Option<[u8; 32]>>(4)? {
        Some(identity) => Some(Sender {
            id: member_id(&identity),
            name: row.get(5)?,
            agent: None,
        }),
        None => None,
    };
    Ok(Some((
        SearchHit {
            chat_id: row.get(0)?,
            chat_name: row.get(1)?,
            message_id: row.get(2)?,
            mine: row.get(3)?,
            sender,
            agent: row.get(6)?,
            at: crate::store::read_uint(row, 7)?,
            segments: segments(snippet),
        },
        Cursor::at(row.get(9)?),
    )))
}

fn segments(snippet: &str) -> Vec<Segment> {
    let mut output = Vec::new();
    let mut start = 0;
    let mut hit = false;
    for (index, marker) in snippet.bytes().enumerate() {
        if !matches!(marker, OPEN_HIT | CLOSE_HIT) {
            continue;
        }
        if start < index {
            output.push(Segment {
                text: snippet[start..index].to_owned(),
                hit,
            });
        }
        hit = marker == OPEN_HIT;
        start = index + 1;
    }
    if start < snippet.len() {
        output.push(Segment {
            text: snippet[start..].to_owned(),
            hit,
        });
    }
    output
}

#[cfg(test)]
mod tests;
