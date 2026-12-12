//! Local media, files and links (wireframe 9.6; ARCHITECTURE.md C1;
//! frontend decision 36; docs/guidelines/envelopes.md E2–E3, app.md F2).

use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

use crate::Core;
use crate::clock::unix_millis;
use crate::outcome::AttachmentView;
use crate::session::Failure;
use crate::store::{StoreError, attachments, read_uint, sql_uint};

mod links;

#[cfg(test)]
use links::text_links;
pub use links::{ChatLink, LinkItem};
use links::{LINKS_PER_MESSAGE, link_page};
pub(crate) use links::{MIGRATION as LINK_MIGRATION, text_view};

const PAGE_SIZE: usize = 60;

// Applied as written; links::MIGRATION replaces its link index.
pub(crate) const MIGRATION: &str = "DROP INDEX attachments_by_chat;
     CREATE INDEX attachments_by_chat ON attachments (chat_id, at, message_id, idx);
     CREATE INDEX media_link_candidates ON messages (chat_id, at, id) WHERE system IS NULL AND retracted = 0
         AND (instr(text, 'https://') > 0 OR instr(text, 'http://') > 0);";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaTab {
    Media,
    Files,
    Links,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ChatMedia {
    Ok {
        items: Vec<MediaItem>,
        links: Vec<LinkItem>,
        next: Option<String>,
    },
    NotFound,
    MediaOff,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaItem {
    pub message_id: String,
    pub at: u64,
    pub attachment: AttachmentView,
}

struct Cursor<'a> {
    at: i64,
    message_id: &'a str,
    idx: u32,
}

impl<'a> Cursor<'a> {
    fn parse(raw: &'a str) -> Option<Self> {
        let (at, rest) = raw.split_once(':')?;
        let (message_id, idx) = rest.rsplit_once(':')?;
        let at = at.parse().ok()?;
        let idx = idx.parse().ok()?;
        (at >= 0).then_some(Self {
            at,
            message_id,
            idx,
        })
    }
}

fn cursor(at: u64, message_id: &str, idx: u32) -> String {
    format!("{at}:{message_id}:{idx}")
}

impl Core {
    pub async fn chat_media(
        &self,
        chat_id: &str,
        tab: MediaTab,
        before: Option<&str>,
    ) -> ChatMedia {
        // Links are text: only attachments wait on the cell's media offer.
        if tab != MediaTab::Links && !self.media_known() {
            return ChatMedia::MediaOff;
        }
        self.with_session(|session| {
            if session.agent.is_some() {
                return Err(Failure::Policy);
            }
            Ok(page(
                session.store.conn(),
                chat_id,
                tab,
                before,
                unix_millis(),
            )?)
        })
        .await
        .unwrap_or(ChatMedia::Failed)
    }
}

fn page(
    conn: &Connection,
    chat_id: &str,
    tab: MediaTab,
    before: Option<&str>,
    now: u64,
) -> Result<ChatMedia, StoreError> {
    if !visible_chat(conn, chat_id)? {
        return Ok(ChatMedia::NotFound);
    }
    let before = match before {
        Some(raw) => {
            let Some(key) = Cursor::parse(raw) else {
                return Ok(ChatMedia::Failed);
            };
            Some(key)
        }
        None => None,
    };
    let now = sql_uint(now)?;
    if tab == MediaTab::Links {
        if before
            .as_ref()
            .is_some_and(|key| key.idx >= LINKS_PER_MESSAGE)
        {
            return Ok(ChatMedia::Failed);
        }
        let (links, next) = link_page(conn, chat_id, before.as_ref(), now)?;
        Ok(ChatMedia::Ok {
            items: Vec::new(),
            links,
            next,
        })
    } else {
        let (items, next) = attachment_page(conn, chat_id, tab, before.as_ref(), now)?;
        Ok(ChatMedia::Ok {
            items,
            links: Vec::new(),
            next,
        })
    }
}

pub(super) fn visible_chat(conn: &Connection, chat_id: &str) -> Result<bool, StoreError> {
    // Retained history is visible in a removed conversation.
    Ok(conn.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM chats c WHERE c.id = ?1
          AND c.group_id IS NOT NULL AND c.kind != 'own' AND c.state != 'superseded'
          AND (c.kind != 'agent' OR EXISTS (SELECT 1 FROM members WHERE chat_id = c.id AND kind = 'agent')))",
    )?.query_row([chat_id], |row| row.get(0))?)
}

macro_rules! attachment_query {
    ($bound:literal) => {
        concat!(
            "SELECT a.message_id, a.at, ",
            attachments::view_cols!(),
            ", ",
            attachments::document_cols!(),
            " FROM attachments a INDEXED BY attachments_by_chat
             JOIN messages m ON (m.chat_id, m.id) = (a.chat_id, a.message_id)
             WHERE a.chat_id = ?1 AND m.system IS NULL AND m.retracted = 0
               AND (m.expires_at IS NULL OR m.expires_at > ?2)
               AND NOT EXISTS (SELECT 1 FROM forgotten f WHERE f.id = m.id)
               AND CASE
                   WHEN lower(a.media_type) IN (",
            crate::media::raster_sql!(),
            ") OR lower(substr(a.media_type, 1, 6)) = 'video/' THEN ?3
                   WHEN lower(substr(a.media_type, 1, 6)) = 'audio/' AND a.waveform IS NOT NULL THEN 0
                   ELSE NOT ?3 END ",
            $bound,
            " ORDER BY a.at DESC, a.message_id DESC, a.idx DESC LIMIT ?4"
        )
    };
}

fn attachment_page(
    conn: &Connection,
    chat_id: &str,
    tab: MediaTab,
    before: Option<&Cursor<'_>>,
    now: i64,
) -> Result<(Vec<MediaItem>, Option<String>), StoreError> {
    let media = tab == MediaTab::Media;
    let limit = PAGE_SIZE as i64 + 1;
    let mut statement = conn.prepare_cached(if before.is_some() {
        attachment_query!("AND (a.at, a.message_id, a.idx) < (?5, ?6, ?7)")
    } else {
        attachment_query!("")
    })?;
    let mut rows = match before {
        Some(key) => statement.query(params![
            chat_id,
            now,
            media,
            limit,
            key.at,
            key.message_id,
            key.idx
        ])?,
        None => statement.query(params![chat_id, now, media, limit])?,
    };
    let mut items = Vec::<MediaItem>::new();
    while let Some(row) = rows.next()? {
        if items.len() == PAGE_SIZE {
            let last = &items[PAGE_SIZE - 1];
            let next = cursor(last.at, &last.message_id, last.attachment.index);
            return Ok((items, Some(next)));
        }
        items.push(MediaItem {
            message_id: row.get(0)?,
            at: read_uint(row, 1)?,
            attachment: attachments::view(row, 2)?,
        });
    }
    Ok((items, None))
}

#[cfg(test)]
mod kind_tests;
#[cfg(test)]
mod tests;
