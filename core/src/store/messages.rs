//! The encrypted timeline, including system lines (ARCHITECTURE.md §1, §7;
//! docs/guidelines/envelopes.md E2; docs/guidelines/app.md F3).

mod queries;

pub(crate) use queries::newly_read;
pub use queries::{Seek, get, page, tail, visible, visible_at, window};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::{StoreError, read_optional_uint, sql_uint};
use crate::outcome::ChangeKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Sending,
    Sent,
    Failed,
    Received,
}

impl State {
    fn text(self) -> &'static str {
        match self {
            State::Sending => "sending",
            State::Sent => "sent",
            State::Failed => "failed",
            State::Received => "received",
        }
    }

    fn parse(text: &str) -> State {
        match text {
            "sending" => State::Sending,
            "sent" => State::Sent,
            "failed" => State::Failed,
            _ => State::Received,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentLine {
    pub key: [u8; 32],
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum System {
    Removed,
    Reset,
    Rejoined,
    DeviceJoined {
        identity: [u8; 32],
    },
    GroupCreated {
        by: [u8; 32],
        name: String,
    },
    MemberAdded {
        by: [u8; 32],
        members: Vec<[u8; 32]>,
    },
    MemberRemoved {
        by: [u8; 32],
        members: Vec<[u8; 32]>,
    },
    MemberLeft {
        member: [u8; 32],
    },
    GroupRenamed {
        by: [u8; 32],
        name: String,
    },
    SettingsChanged {
        by: [u8; 32],
    },
    TimerSet {
        by: [u8; 32],
        seconds: Option<u32>,
    },
    AgentProposed {
        by: [u8; 32],
        agent: AgentLine,
        until: i64,
    },
    AgentAdded {
        by: [u8; 32],
        agent: AgentLine,
        until: i64,
    },
    AgentRemoved {
        by: [u8; 32],
        agent: AgentLine,
    },
    AgentsForbidden {
        by: [u8; 32],
        removed: Vec<AgentLine>,
    },
    /// What the link offered, first in a room joined from it (agents.md A8).
    EngagementOpener {
        agent: AgentLine,
        text: crate::engagement::OpenerText,
    },
    /// The close commit (agents.md A10): the room closed, and these agents
    /// left with it.
    EngagementClosed {
        agents: Vec<AgentLine>,
    },
    ChangeNotAllowed {
        change: ChangeKind,
    },
    Refused {
        code: String,
        change: ChangeKind,
    },
    CallMissed {
        video: bool,
    },
    CallNoAnswer {
        video: bool,
    },
    CallDeclined {
        by_me: bool,
    },
    CallEnded {
        video: bool,
        seconds: u64,
    },
    CallFailed,
}

#[derive(Clone, Debug)]
pub struct Message {
    pub id: String,
    pub mine: bool,
    pub text: String,
    pub at: u64,
    pub state: State,
    pub system: Option<System>,
    pub sender: Option<[u8; 32]>,
    pub reply_to: Option<String>,
    pub forwarded: bool,
    pub mentions_me: bool,
    pub edited_at: Option<u64>,
    pub edit_event: Option<String>,
    pub retracted: bool,
    pub expires_at: Option<u64>,
}

// The sender's text grammar marker beside the authoritative source (T5);
// NULL for every row written before it and every unmarked text. The marker
// counts only while `format_event` names the revision it was written with
// (NULL for the original), so a text a release without markers rewrites,
// or a portable copy of an edit, never keeps or gains a marker it did not
// bring.
pub(super) const FORMAT_MIGRATION: &str = "
    ALTER TABLE messages ADD COLUMN text_format INTEGER;
    ALTER TABLE messages ADD COLUMN format_event TEXT;";

/// The marker of the source's current revision, as every read takes it.
macro_rules! bound_format {
    () => {
        "CASE WHEN m.format_event IS m.edit_event THEN m.text_format END"
    };
}
pub(crate) use bound_format;

// Only authenticated group admission lines write this local index.
pub(super) const AGENT_ADMISSIONS_MIGRATION: &str =
    "CREATE INDEX messages_agent_admission ON messages (chat_id, json_extract(system, '$.agent.key'))
     WHERE json_extract(system, '$.kind') = 'agent_added'";

pub(crate) fn agent_joined_at(
    conn: &Connection,
    chat_id: &str,
    key: &[u8; 32],
) -> Result<Option<u64>, StoreError> {
    let key = serde_json::to_string(key).map_err(|_| StoreError::Db)?;
    Ok(conn
        .prepare_cached(
            "SELECT at FROM messages
             WHERE chat_id = ?1 AND json_extract(system, '$.kind') = 'agent_added'
               AND json_extract(system, '$.agent.key') = ?2
             ORDER BY rowid DESC LIMIT 1",
        )?
        .query_row(params![chat_id, key], |row| row.get::<_, i64>(0))
        .optional()?
        .and_then(|at| u64::try_from(at).ok()))
}

/// Positive rowids order live deliveries by arrival; negative rowids are
/// read archive rows. `at` is only the time label. The store never vacuums.
#[derive(Clone, Debug)]
pub struct Stored {
    pub rowid: i64,
    pub has_attachments: bool,
    pub has_card: bool,
    /// The sender's marker for the text's grammar, kept as received
    /// (text.md T5); `None` for an unmarked text, every other row, and a
    /// source whose current revision did not bring it.
    pub text_format: Option<u8>,
    /// How many times my unsent text's words were replaced (dispatch.rs):
    /// an older copy of the row never brings earlier words back.
    pub text_version: u32,
    pub message: Message,
}

/// The opaque cursor of the oldest message in a page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cursor(i64);

impl Cursor {
    pub fn of(stored: &Stored) -> Cursor {
        Cursor(stored.rowid)
    }

    pub fn text(self) -> String {
        self.0.to_string()
    }

    pub fn parse(text: &str) -> Option<Cursor> {
        text.parse().ok().map(Cursor)
    }

    /// The cursor of the row at `rowid`, for a query that read only the rowid.
    pub(crate) fn at(rowid: i64) -> Cursor {
        Cursor(rowid)
    }

    /// The exclusive arrival bound this cursor stands for, to bind in SQL.
    pub(crate) fn position(self) -> i64 {
        self.0
    }
}

/// Return a message on its first live delivery, even if it was read in history.
pub fn insert(
    conn: &Connection,
    chat_id: &str,
    message: Message,
) -> Result<Option<Stored>, StoreError> {
    insert_text(conn, chat_id, message, None)
}

/// [`insert`] for a text or caption with its format marker, written with
/// the source in one statement. A live copy of an archived row takes its
/// marker with its words; an edited or retracted row keeps both.
pub fn insert_text(
    conn: &Connection,
    chat_id: &str,
    mut message: Message,
    text_format: Option<u8>,
) -> Result<Option<Stored>, StoreError> {
    let system = message
        .system
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|_| StoreError::Db)?;
    // Promote the archive's position, not its expiry or an older copy of its words.
    let saved = conn
        .query_row(
            "INSERT INTO messages (
                rowid, chat_id, id, mine, text, at, state, system, sender, reply_to, forwarded,
                edited_at, edit_event, retracted, expires_at, mentions_me, text_format
             )
             SELECT max(coalesce((SELECT max(rowid) FROM messages WHERE rowid > 0), 0),
                        (SELECT value FROM message_order_floor WHERE id = 1)) + 1,
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13,
                    CASE WHEN ?7 IS NULL THEN ?5 + (SELECT timer FROM chats WHERE id = ?1) * 1000 END,
                    ?14, ?15
             WHERE NOT EXISTS (SELECT 1 FROM forgotten WHERE id = ?2)
             ON CONFLICT(chat_id, id) DO UPDATE SET
                 rowid = excluded.rowid, at = excluded.at,
                 text = CASE WHEN messages.edited_at IS NOT NULL OR messages.retracted = 1
                             THEN messages.text ELSE excluded.text END,
                 text_format = CASE WHEN messages.edited_at IS NOT NULL OR messages.retracted = 1
                             THEN messages.text_format ELSE excluded.text_format END,
                 state = excluded.state, sender = excluded.sender,
                 reply_to = excluded.reply_to, forwarded = excluded.forwarded,
                 mentions_me = excluded.mentions_me
             WHERE messages.rowid <= 0 AND excluded.system IS NULL
                 AND excluded.state IN ('sent', 'received') AND messages.mine = excluded.mine
                 AND (messages.sender IS NULL OR messages.sender = excluded.sender)
             RETURNING rowid, CASE WHEN edited_at IS NOT NULL OR retracted = 1 THEN text END,
                       edited_at, edit_event, retracted, expires_at,
                       CASE WHEN format_event IS edit_event THEN text_format END",
            params![
                chat_id,
                message.id,
                message.mine,
                message.text,
                message.at as i64,
                message.state.text(),
                system,
                message.sender,
                message.reply_to,
                message.forwarded,
                message.edited_at.map(sql_uint).transpose()?,
                message.edit_event,
                message.retracted,
                message.mentions_me,
                text_format,
            ],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    read_optional_uint(row, 2)?,
                    row.get(3)?,
                    row.get(4)?,
                    read_optional_uint(row, 5)?,
                    row.get(6)?,
                ))
            },
        )
        .optional()?;
    let Some((rowid, retained_text, edited_at, edit_event, retracted, expires_at, text_format)) =
        saved
    else {
        return Ok(None);
    };
    if let Some(text) = retained_text {
        message.text = text;
    }
    message.edited_at = edited_at;
    message.edit_event = edit_event;
    message.retracted = retracted;
    message.expires_at = expires_at;
    conn.execute(
        "UPDATE chats SET updated_at = max(updated_at, ?2) WHERE id = ?1",
        params![chat_id, message.at as i64],
    )?;
    Ok(Some(Stored {
        rowid,
        has_attachments: false,
        has_card: false,
        text_format,
        text_version: 0,
        message,
    }))
}

pub fn system_line(
    conn: &Connection,
    chat_id: &str,
    system: System,
    now: u64,
) -> Result<Stored, StoreError> {
    insert(
        conn,
        chat_id,
        Message {
            id: crate::codec::new_id(),
            mine: false,
            text: String::new(),
            at: now,
            state: State::Received,
            system: Some(system),
            sender: None,
            reply_to: None,
            forwarded: false,
            mentions_me: false,
            edited_at: None,
            edit_event: None,
            retracted: false,
            expires_at: None,
        },
    )?
    .ok_or(StoreError::Db)
}

pub fn set_state(
    conn: &Connection,
    chat_id: &str,
    id: &str,
    state: State,
) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE messages SET state = ?3 WHERE chat_id = ?1 AND id = ?2",
        params![chat_id, id, state.text()],
    )?;
    Ok(())
}

#[cfg(test)]
mod history_tests;
