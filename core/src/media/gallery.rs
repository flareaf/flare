//! Local viewer projection and chronological attachment neighbors (wireframe 9.4;
//! docs/guidelines/app.md F2, F6, envelopes.md E2).

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use super::index::visible_chat;
use crate::Core;
use crate::clock::unix_millis;
use crate::messages::render_one;
use crate::outcome::Message;
use crate::session::Failure;
use crate::store::{StoreError, chats, messages, sql_uint};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaAddress {
    pub message_id: String,
    pub index: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum MediaView {
    Ok {
        message: Box<Message>,
        previous: Option<MediaAddress>,
        next: Option<MediaAddress>,
    },
    NotFound,
    MediaOff,
    Failed,
}

impl Core {
    /// Read one visible message and the exact attachments either side of it.
    pub async fn media_view(&self, chat_id: &str, message_id: &str, index: u32) -> MediaView {
        if !self.media_known() {
            return MediaView::MediaOff;
        }
        self.with_session(|session| {
            if session.agent.is_some() {
                return Err(Failure::Policy);
            }
            Ok(view(
                session.store.conn(),
                chat_id,
                message_id,
                index,
                unix_millis(),
                &session.me(),
            )?)
        })
        .await
        .unwrap_or(MediaView::Failed)
    }
}

macro_rules! visible_message {
    ($index:literal) => {
        concat!(
            " FROM attachments a ",
            $index,
            " CROSS JOIN messages m ON (m.chat_id, m.id) = (a.chat_id, a.message_id)
              WHERE a.chat_id = ?1 AND m.system IS NULL AND m.retracted = 0
                AND (m.expires_at IS NULL OR m.expires_at > ?2)
                AND NOT EXISTS (SELECT 1 FROM forgotten f WHERE f.id = m.id)"
        )
    };
}

fn view(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
    index: u32,
    now: u64,
    me: &[u8; 32],
) -> Result<MediaView, StoreError> {
    if !visible_chat(conn, chat_id)? {
        return Ok(MediaView::NotFound);
    }
    let now = sql_uint(now)?;
    let at = conn
        .prepare_cached(concat!(
            "SELECT a.at",
            visible_message!(""),
            " AND (a.message_id, a.idx) = (?3, ?4)"
        ))?
        .query_row(params![chat_id, now, message_id, index], |row| row.get(0))
        .optional()?;
    let Some(at) = at else {
        return Ok(MediaView::NotFound);
    };
    let chat = chats::by_id(conn, chat_id)?.ok_or(StoreError::Db)?;
    let stored = messages::get(conn, chat_id, message_id)?.ok_or(StoreError::Db)?;
    let message = render_one(conn, &chat, me, &stored)?;
    let Some(position) = message
        .attachments
        .iter()
        .position(|file| file.index == index)
    else {
        return Ok(MediaView::NotFound);
    };
    let address = |index| MediaAddress {
        message_id: message_id.to_owned(),
        index,
    };
    let previous = if position > 0 {
        Some(address(message.attachments[position - 1].index))
    } else {
        neighbor(conn, chat_id, message_id, at, now, true)?
    };
    let next = if let Some(file) = message.attachments.get(position + 1) {
        Some(address(file.index))
    } else {
        neighbor(conn, chat_id, message_id, at, now, false)?
    };
    Ok(MediaView::Ok {
        message: Box::new(message),
        previous,
        next,
    })
}

macro_rules! neighbor_query {
    ($comparison:literal, $direction:literal) => {
        concat!(
            "SELECT a.message_id, a.idx",
            visible_message!("INDEXED BY attachments_by_chat"),
            " AND a.message_id != ?4 AND (a.at, a.message_id, a.idx) ",
            $comparison,
            " (?3, ?4, ?5) ORDER BY a.at ",
            $direction,
            ", a.message_id ",
            $direction,
            ", a.idx ",
            $direction,
            " LIMIT 1"
        )
    };
}

fn neighbor(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
    at: i64,
    now: i64,
    previous: bool,
) -> Result<Option<MediaAddress>, StoreError> {
    // Keep attachments as the outer table so the range is walked in index order.
    // Jump to the outer edge of the current message's tuple range.
    let (query, edge) = if previous {
        (neighbor_query!("<", "DESC"), i64::MIN)
    } else {
        (neighbor_query!(">", "ASC"), i64::MAX)
    };
    Ok(conn
        .prepare_cached(query)?
        .query_row(params![chat_id, now, at, message_id, edge], |row| {
            Ok(MediaAddress {
                message_id: row.get(0)?,
                index: row.get(1)?,
            })
        })
        .optional()?)
}

#[cfg(test)]
mod tests;
