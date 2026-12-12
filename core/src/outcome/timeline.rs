//! Timeline authors, notices and formatted text as presentation data
//! (DESIGN.md V7; docs/guidelines/app.md F3, F6; docs/guidelines/envelopes.md
//! E3; docs/guidelines/text.md T5).

use serde::{Deserialize, Serialize};

use super::{AgentBadge, AskView, ChangeKind, ChatSummary, Reaction, ReplyTo};
use crate::engagement::OpenerText;
pub use crate::text::format::TextFormat;

mod blocks;
pub use blocks::{ListItem, Omitted, TableCell, TableRow, TextBlock, TextRun};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Sender {
    pub id: String,
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<Box<AgentBadge>>,
}

/// Something that happened in a chat, shown as a line in its timeline.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum SystemLine {
    Removed,
    Reset,
    Rejoined,
    DeviceJoined {
        identity: String,
        member: Option<Sender>,
    },
    GroupCreated {
        by: Option<Sender>,
        name: String,
    },
    MemberAdded {
        by: Option<Sender>,
        members: Vec<Sender>,
    },
    MemberRemoved {
        by: Option<Sender>,
        members: Vec<Sender>,
    },
    MemberLeft {
        member: Sender,
    },
    GroupRenamed {
        by: Option<Sender>,
        name: String,
    },
    SettingsChanged {
        by: Option<Sender>,
    },
    TimerSet {
        by: Option<Sender>,
        seconds: Option<u32>,
    },
    AgentProposed {
        by: Option<Sender>,
        agent: Sender,
        until: i64,
    },
    AgentAdded {
        by: Option<Sender>,
        agent: Sender,
        until: i64,
    },
    AgentRemoved {
        by: Option<Sender>,
        agent: Sender,
    },
    AgentsForbidden {
        by: Option<Sender>,
        removed: Vec<Sender>,
    },
    /// What the link offered, first in a room joined from it (agents.md A8).
    EngagementOpener {
        agent: Sender,
        #[serde(flatten)]
        text: OpenerText,
    },
    /// The room closed (agents.md A10); these agents left with it.
    EngagementClosed {
        agents: Vec<Sender>,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageState {
    Sending,
    Sent,
    Read,
    Failed,
    Received,
}

/// How a text is drawn (docs/guidelines/text.md T5): as written, as today's
/// software subset for an authenticated agent's unmarked text, or as format
/// v1 because its sender marked it so.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TextMode {
    #[default]
    Literal,
    Software,
    V1,
}

impl TextMode {
    pub fn is_literal(&self) -> bool {
        *self == TextMode::Literal
    }
}

/// A link in a draft's preview: where it is and its host, inert. A draft
/// has no message to authorize an action against.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DraftLink {
    pub start: u32,
    pub end: u32,
    pub host: String,
}

/// The composer's on-device projection of a draft: its cleaned source and
/// size against the T2 limit, and the blocks it would show. Nothing is
/// stored, fetched or resolved to make it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum DraftText {
    Ok {
        text: String,
        /// Cleaned UTF-8 bytes, at most `MAX_TEXT_BYTES`.
        bytes: u32,
        #[serde(skip_serializing_if = "TextMode::is_literal")]
        text_mode: TextMode,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        blocks: Vec<TextBlock>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        links: Vec<DraftLink>,
    },
    /// Nothing but whitespace or hidden characters.
    Empty,
    /// Over the limit after cleaning; `bytes` is the whole cleaned size.
    TooLong { bytes: u32 },
    /// The projection could not be made; the bridge's fallback, never a
    /// reason to send.
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Message {
    pub id: String,
    pub mine: bool,
    pub text: String,
    pub at: u64,
    pub state: MessageState,
    pub read_at: Option<u64>,
    pub system: Option<Box<SystemLine>>,
    pub sender: Option<Sender>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask: Option<Box<AskView>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub card: Option<Box<super::CardView>>,
    pub reply_to: Option<ReplyTo>,
    pub forwarded: bool,
    pub mentions_me: bool,
    pub attachments: Vec<super::AttachmentView>,
    /// The checked link runs of ordinary text or a caption, in text order;
    /// omitted when there are none (docs/guidelines/text.md T4).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<super::TextLink>,
    /// How `text` is drawn; omitted for literal text (text.md T5).
    #[serde(skip_serializing_if = "TextMode::is_literal")]
    pub text_mode: TextMode,
    /// Software or format v1 text as blocks of runs over `text`, derived
    /// on this device from the source and its author; omitted when literal.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<TextBlock>,
    /// The known grammar the sender chose for `text` (T5), kept when the
    /// text is drawn literally anyway, as over the block or run bound, so
    /// an edit or a forward keeps the sender's choice; omitted when the
    /// sender chose none or one this release does not know.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_format: Option<TextFormat>,
    pub reactions: Vec<Reaction>,
    /// Pinned for everyone in this chat, as this device shows it; omitted
    /// when not.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
    /// Present only on a failed text of mine the cell provably never took:
    /// the opaque local version `revise_failed_text` must name to replace
    /// its words, which Retry never does. Omitted otherwise, including a
    /// failure whose delivery is unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    /// On every text of mine: how many times its unsent words were
    /// replaced. A copy with a lower number is older than one shown and
    /// never brings earlier words or state back. Omitted on other rows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_version: Option<u32>,
    pub edited: bool,
    pub edited_at: Option<u64>,
    pub retracted: bool,
    pub expires_at: Option<u64>,
    /// When this device learned of it, for ordering only: a message that
    /// arrived later has a larger `order`. `at` is the time label.
    pub order: i64,
    /// Where a page of older messages starts; opaque to the webview.
    pub cursor: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
#[allow(
    clippy::large_enum_variant,
    reason = "One page is returned at a time; don't allocate a separate chat summary for every read."
)]
pub enum Messages {
    Ok {
        chat: ChatSummary,
        messages: Vec<Message>,
        /// Whether older messages remain before this page.
        more: bool,
    },
    NotFound,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum MarkRead {
    Ok,
    NotFound,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
#[allow(
    clippy::large_enum_variant,
    reason = "Return the owned message without another allocation on every send."
)]
pub enum Send {
    Queued { message: Message },
    Removed,
    NotAllowed,
    Empty,
    TooLong,
    NotFound,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
#[allow(
    clippy::large_enum_variant,
    reason = "Return the owned message without another allocation on every retry."
)]
pub enum Retry {
    Queued { message: Message },
    Removed,
    NotAllowed,
    NotFound,
    Failed,
}

/// Where a bounded window of one chat's history is centred. Cursors are the
/// opaque `cursor` of a message or a window edge; `around` names an exact
/// message id in this chat, never a time or a notification slot (F3).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum Anchor {
    Latest,
    FirstUnread,
    Around { message_id: String },
    Before { cursor: String },
    After { cursor: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
#[allow(
    clippy::large_enum_variant,
    reason = "One window is returned at a time, like a page of messages."
)]
pub enum Window {
    Ok {
        chat: ChatSummary,
        /// Oldest first, at most the requested limit.
        messages: Vec<Message>,
        /// Continue with `before` this cursor; absent when nothing older is visible.
        older: Option<String>,
        /// Continue with `after` this cursor; absent when nothing newer is visible.
        newer: Option<String>,
        /// The first unread message in the whole chat, wherever it is.
        first_unread_id: Option<String>,
        /// `after` this cursor finds what arrives later than this snapshot.
        tail_cursor: Option<String>,
    },
    /// The named message is missing, retracted or expired.
    Unavailable,
    NotFound,
    Failed,
}
