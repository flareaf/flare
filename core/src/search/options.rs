//! The bounds of one page of search, checked before the store is touched
//! (wireframe 9.7; docs/guidelines/app.md F3; envelopes.md E2).

use rusqlite::Connection;
use serde::Deserialize;

use crate::codec::{b64url, unb64url};
use crate::member_id;
use crate::store::StoreError;
use crate::store::messages::Cursor;

use super::{MAX_PAGE, PAGE};

/// Where to look and which page: every bound is optional and checked on
/// this device. `fromMs` is inclusive and `untilMs` exclusive over the time
/// a message shows; `before` is the `nextCursor` of the previous page.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SearchOptions {
    pub chat_id: Option<String>,
    pub sender: Option<SearchSender>,
    pub from_ms: Option<u64>,
    pub until_ms: Option<u64>,
    pub before: Option<String>,
    pub limit: Option<u32>,
}

/// Who wrote it: me, or one member by the id the app was given for them,
/// never by a display name.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SearchSender {
    Me,
    Member { id: String },
}

/// The checked bounds of one page, bound into the query as given.
#[derive(Clone, Debug, Default)]
pub(crate) struct Scope<'a> {
    pub chat_id: Option<&'a str>,
    /// `Some(true)` for mine, `Some(false)` with `sender` or `author` for
    /// one member.
    pub mine: Option<bool>,
    /// A member found on the roster, filtered by identity in SQL.
    pub sender: Option<[u8; 32]>,
    /// A well-formed member id the roster does not know (someone who left
    /// before this device joined): matched on each candidate hit's author.
    pub author: Option<&'a str>,
    pub from: Option<i64>,
    pub until: Option<i64>,
    pub before: Option<Cursor>,
    pub limit: u32,
}

/// The options as query bounds, or `None` when one is malformed.
pub(super) fn checked(options: &SearchOptions) -> Option<Scope<'_>> {
    let time = |ms: Option<u64>| ms.map(i64::try_from).transpose().ok();
    let (from, until) = (time(options.from_ms)?, time(options.until_ms)?);
    if from.zip(until).is_some_and(|(from, until)| from > until) {
        return None;
    }
    let before = match options.before.as_deref() {
        Some(text) => Some(Cursor::parse(text)?),
        None => None,
    };
    let mine = match &options.sender {
        None => None,
        Some(SearchSender::Me) => Some(true),
        Some(SearchSender::Member { id }) => {
            let bytes = unb64url(id).filter(|bytes| bytes.len() == 16)?;
            (b64url(&bytes) == *id).then_some(Some(false))?
        }
    };
    Some(Scope {
        chat_id: options.chat_id.as_deref(),
        mine,
        sender: None,
        author: None,
        from,
        until,
        before,
        limit: options.limit.unwrap_or(PAGE).clamp(1, MAX_PAGE),
    })
}

/// Binds a member sender: by identity when the roster knows it, else by its
/// id on the hits themselves, so no history outside the search is read.
pub(super) fn bind_sender<'a>(
    conn: &Connection,
    scope: &mut Scope<'a>,
    sender: Option<&'a SearchSender>,
) -> Result<(), StoreError> {
    if let Some(SearchSender::Member { id }) = sender {
        match member_key(conn, scope.chat_id, id)? {
            Some(key) => scope.sender = Some(key),
            None => scope.author = Some(id),
        }
    }
    Ok(())
}

/// The identity behind a member id among this chat's members (or every
/// chat's) and direct peers, past members included.
pub(super) fn member_key(
    conn: &Connection,
    chat_id: Option<&str>,
    id: &str,
) -> Result<Option<[u8; 32]>, StoreError> {
    let mut select = conn.prepare_cached(
        "SELECT identity FROM members WHERE ?1 IS NULL OR chat_id = ?1
         UNION SELECT peer_identity FROM chats
         WHERE peer_identity IS NOT NULL AND (?1 IS NULL OR id = ?1)",
    )?;
    let mut rows = select.query([chat_id])?;
    while let Some(row) = rows.next()? {
        if let Ok(key) = <[u8; 32]>::try_from(row.get::<_, Vec<u8>>(0)?.as_slice())
            && member_id(&key) == id
        {
            return Ok(Some(key));
        }
    }
    Ok(None)
}
