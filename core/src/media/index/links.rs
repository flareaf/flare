//! Links in a person's own copy of a chat: the local Links page, the link
//! runs and formatted blocks of a message and the checked open and copy
//! actions, all read through the one scanner in the mode the stored marker
//! and the authenticated author select (wireframe 9.6; docs/guidelines/text.md
//! T4, T5; app.md F2, F3). None of it depends on the cell offering media.

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use super::{Cursor, PAGE_SIZE, cursor, visible_chat};
use crate::Core;
use crate::clock::unix_millis;
use crate::outcome::{TextBlock, TextMode};
use crate::store::{StoreError, read_uint, sql_uint};
use crate::text::format::{self, Projection};
use crate::text::links::{LinkTarget, MAX_LINKS, Occurrence, TextLink, revision, scan_links};

pub(super) const LINK_SCAN_LIMIT: usize = 256;
pub(super) const LINKS_PER_MESSAGE: u32 = MAX_LINKS as u32;

// A superset of what the scanner accepts: either scheme in any ASCII case.
macro_rules! link_candidate {
    () => {
        "system IS NULL AND retracted = 0
         AND (text LIKE '%http://%' OR text LIKE '%https://%')"
    };
}

pub(crate) const MIGRATION: &str = concat!(
    "DROP INDEX media_link_candidates;
     CREATE INDEX media_links_by_chat ON messages (chat_id, at, id) WHERE ",
    link_candidate!(),
    ";"
);

// Only prose: an ask or a contact card is shown as something else.
macro_rules! prose {
    () => {
        "(m.expires_at IS NULL OR m.expires_at > ?2)
         AND NOT EXISTS (SELECT 1 FROM forgotten f WHERE f.id = m.id)
         AND NOT EXISTS (SELECT 1 FROM asks a WHERE (a.chat_id, a.message_id) = (m.chat_id, m.id))
         AND NOT EXISTS (SELECT 1 FROM cards c WHERE (c.chat_id, c.message_id) = (m.chat_id, m.id))"
    };
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkItem {
    pub at: u64,
    pub host: String,
    pub target: LinkTarget,
}

/// A link handle checked against the message as this device holds it now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChatLink {
    /// Still the same text: the exact spelling to copy and the parsed
    /// address to open.
    Current {
        destination: String,
        open: String,
    },
    /// The message changed, or this link is no longer at that place in it.
    Stale,
    /// The chat or message is gone, deleted, forgotten or expired.
    NotFound,
    /// Not for this session: links are a person's, not an agent host's.
    Denied,
    Failed,
}

impl Core {
    /// Reopens the account's chat and message for one action on one link.
    pub async fn chat_link(&self, target: &LinkTarget) -> ChatLink {
        let checked = self
            .with_session(|session| {
                if session.agent.is_some() {
                    return Ok(Some(ChatLink::Denied));
                }
                let conn = session.store.conn();
                if !visible_chat(conn, &target.chat_id)? {
                    return Ok(Some(ChatLink::NotFound));
                }
                // A document's link is checked against its page, re-projected
                // from the cached file (text.md T6).
                if let Some(locus) = target.document {
                    return Ok(self.document_link_in(session, target, locus));
                }
                Ok(Some(current(conn, target, unix_millis())?))
            })
            .await;
        match (checked, target.document) {
            (Ok(Some(link)), _) => link,
            // A DOCX page's link and a PDF's link annotation are read again
            // off the session lock.
            (Ok(None), Some(locus)) => match self.docx_link(target, locus).await {
                Some(link) => link,
                None => self.pdf_link(target, locus).await,
            },
            _ => ChatLink::Failed,
        }
    }
}

pub(super) fn current(
    conn: &Connection,
    target: &LinkTarget,
    now: u64,
) -> Result<ChatLink, StoreError> {
    let row = conn
        .prepare_cached(concat!(
            "SELECT m.sender, m.text, m.edit_event, ",
            crate::store::messages::bound_format!(),
            " FROM messages m
             WHERE (m.chat_id, m.id) = (?1, ?3) AND m.system IS NULL AND m.retracted = 0 AND ",
            prose!()
        ))?
        .query_row(
            params![target.chat_id, sql_uint(now)?, target.message_id],
            |row| {
                Ok((
                    row.get::<_, Option<[u8; 32]>>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<u8>>(3)?,
                ))
            },
        )
        .optional()?;
    let Some((sender, text, edit, marker)) = row else {
        return Ok(ChatLink::NotFound);
    };
    if revision(&text, edit.as_deref()) != target.revision {
        return Ok(ChatLink::Stale);
    }
    let mode = text_mode(conn, sender.as_ref(), marker)?;
    Ok(scan_links(&text, format::syntax(mode))
        .into_iter()
        .nth(target.occurrence as usize)
        .filter(|link| link.destination == target.destination)
        .map_or(ChatLink::Stale, |link| ChatLink::Current {
            destination: link.destination.to_owned(),
            open: link.open_url().to_owned(),
        }))
}

/// How a stored text is drawn: its known marker decides; without one an
/// authenticated agent's text is software text and everyone else's is
/// literal (text.md T5).
pub(crate) fn text_mode(
    conn: &Connection,
    sender: Option<&[u8; 32]>,
    marker: Option<u8>,
) -> Result<TextMode, StoreError> {
    let Some(key) = sender.filter(|_| marker.is_none()) else {
        return Ok(format::mode(marker, false));
    };
    let agent: bool = conn
        .prepare_cached("SELECT EXISTS (SELECT 1 FROM agent_cards WHERE agent_key = ?1)")?
        .query_row([key.as_slice()], |row| row.get(0))?;
    Ok(format::mode(None, agent))
}

/// A prose message as its bubble shows it: the effective mode, the checked
/// link runs and the blocks, from one scan of the current source.
pub(crate) struct TextView {
    pub mode: TextMode,
    pub links: Vec<TextLink>,
    pub blocks: Vec<TextBlock>,
}

pub(crate) fn text_view(
    conn: &Connection,
    target: (&str, &str),
    sender: Option<&[u8; 32]>,
    text: &str,
    edit: Option<&str>,
    marker: Option<u8>,
) -> Result<TextView, StoreError> {
    let mode = text_mode(conn, sender, marker)?;
    let Projection {
        mode,
        links,
        blocks,
    } = format::project(text, mode);
    Ok(TextView {
        mode,
        links: handles(target, text, edit, links),
        blocks,
    })
}

/// The link runs of one prose message, as its Links page and actions read it.
pub(crate) fn text_links(
    conn: &Connection,
    target: (&str, &str),
    sender: Option<&[u8; 32]>,
    text: &str,
    edit: Option<&str>,
    marker: Option<u8>,
) -> Result<Vec<TextLink>, StoreError> {
    if !text.contains("://") {
        return Ok(Vec::new());
    }
    let mode = text_mode(conn, sender, marker)?;
    Ok(handles(
        target,
        text,
        edit,
        scan_links(text, format::syntax(mode)),
    ))
}

fn handles(
    (chat_id, message_id): (&str, &str),
    text: &str,
    edit: Option<&str>,
    found: Vec<Occurrence<'_>>,
) -> Vec<TextLink> {
    if found.is_empty() {
        return Vec::new();
    }
    let revision = revision(text, edit);
    found
        .into_iter()
        .map(|link| TextLink {
            start: link.utf16.start,
            end: link.utf16.end,
            host: link.host,
            target: LinkTarget {
                chat_id: chat_id.to_owned(),
                message_id: message_id.to_owned(),
                revision: revision.clone(),
                occurrence: link.index,
                destination: link.destination.to_owned(),
                document: None,
            },
            area: None,
        })
        .collect()
}

macro_rules! link_query {
    ($bound:literal) => {
        concat!(
            "SELECT m.id, m.at, m.sender, m.edit_event, ",
            crate::store::messages::bound_format!(),
            ", CASE WHEN ",
            prose!(),
            " THEN m.text END
             FROM messages m INDEXED BY media_links_by_chat
             WHERE m.chat_id = ?1 AND ",
            link_candidate!(),
            $bound,
            " ORDER BY m.at DESC, m.id DESC LIMIT ?3"
        )
    };
}

pub(super) fn link_page(
    conn: &Connection,
    chat_id: &str,
    before: Option<&Cursor<'_>>,
    now: i64,
) -> Result<(Vec<LinkItem>, Option<String>), StoreError> {
    // The partial index skips messages without scheme text. Even if none of
    // the candidates are visible links, this request walks only one chunk.
    let limit = LINK_SCAN_LIMIT as i64 + 1;
    let mut statement = conn.prepare_cached(if before.is_some() {
        link_query!(" AND (m.at, m.id) <= (?4, ?5)")
    } else {
        link_query!("")
    })?;
    let mut rows = match before {
        Some(key) => statement.query(params![chat_id, now, limit, key.at, key.message_id])?,
        None => statement.query(params![chat_id, now, limit])?,
    };
    let mut items = Vec::<LinkItem>::new();
    let mut last_idx = 0;
    for scanned in 1..=LINK_SCAN_LIMIT {
        let Some(row) = rows.next()? else {
            break;
        };
        let id = row.get_ref(0)?.as_str().map_err(|_| StoreError::Db)?;
        let at = read_uint(row, 1)?;
        if let rusqlite::types::ValueRef::Text(text) = row.get_ref(5)? {
            let text = std::str::from_utf8(text).map_err(|_| StoreError::Db)?;
            let sender = row.get::<_, Option<[u8; 32]>>(2)?;
            let edit = row.get::<_, Option<String>>(3)?;
            let marker = row.get::<_, Option<u8>>(4)?;
            let skip = before
                .filter(|key| at == key.at as u64 && key.message_id == id)
                .map_or(0, |key| key.idx + 1);
            let target = (chat_id, id);
            let links = text_links(conn, target, sender.as_ref(), text, edit.as_deref(), marker)?;
            for link in links.into_iter().skip(skip as usize) {
                if items.len() == PAGE_SIZE {
                    let last = &items[PAGE_SIZE - 1];
                    let next = cursor(last.at, &last.target.message_id, last_idx);
                    return Ok((items, Some(next)));
                }
                last_idx = link.target.occurrence;
                items.push(LinkItem {
                    at,
                    host: link.host,
                    target: link.target,
                });
            }
        }
        if scanned == LINK_SCAN_LIMIT {
            // Advance past even an empty candidate so sparse pages make progress.
            let key = cursor(at, id, LINKS_PER_MESSAGE - 1);
            return Ok((items, rows.next()?.is_some().then_some(key)));
        }
    }
    Ok((items, None))
}
