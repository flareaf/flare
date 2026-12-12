//! What the draft commands come to, as closed unions (docs/guidelines/app.md
//! F3, F6; envelopes.md E1, E3; text.md T2, T5). A draft stays on this
//! device; its reply is read from the live message each time, never kept as
//! a copy; a revision is an opaque counter the webview hands back.

use serde::{Deserialize, Serialize};

use super::{Message, ReplyTo, TextFormat};

/// A member picked in a draft: the local member id, and the name and UTF-16
/// offset the composer placed it at, with the exact format marks a
/// formatting command wrote against it. Checked again when it is sent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftMention {
    pub id: String,
    pub name: String,
    pub start: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marks: Option<MentionMarks>,
}

/// The marks directly before and after a pick, each at most four of `*`,
/// `_`, `` ` `` and `~`; the pick may stand inside them while they are
/// unchanged.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MentionMarks {
    pub before: String,
    pub after: String,
}

/// A chat's saved draft at `revision`: revision 0 and no text before its
/// first write, and no text once cleared or sent.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatDraft {
    pub revision: u64,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_format: Option<TextFormat>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<DraftMention>,
    /// The message it replies to as it stands now; absent when none was
    /// picked or that message is gone, deleted or due.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<ReplyTo>,
    /// A reply was picked and its message is gone, deleted or due now: the
    /// composer says so. Only the fact, never what it quoted.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub reply_gone: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum LoadDraft {
    Ok {
        draft: ChatDraft,
    },
    /// An agent's session: drafts are a person's own.
    NotAllowed,
    NotFound,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum StoreDraft {
    /// Kept, or cleared when it held no words, under this new revision.
    Ok {
        revision: u64,
    },
    /// Another write holds `revision`; nothing was stored.
    Conflict {
        revision: u64,
    },
    /// Over 1 MiB once cleaned; nothing was stored. A draft past one
    /// message's limit but within this is kept, never cut.
    TooLong,
    /// A mention or reply that is no well-formed local id or offset.
    Invalid,
    NotAllowed,
    NotFound,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
#[allow(
    clippy::large_enum_variant,
    reason = "Return the owned message without another allocation on every send."
)]
pub enum CommitDraft {
    /// The saved revision was queued, now or by an earlier commit of the
    /// same revision; the draft is cleared under `revision`.
    Queued {
        message: Message,
        revision: u64,
    },
    /// The asked revision is not the saved one; nothing was sent.
    Conflict {
        revision: u64,
    },
    /// That revision was sent before and its message is gone; nothing was
    /// sent again.
    Spent {
        revision: u64,
    },
    /// The saved revision holds no words; nothing was sent.
    Empty,
    /// The saved words are over the limit (T2); the draft is kept.
    TooLong,
    Removed,
    /// An agent's session, an admins-only room or a chat being left.
    NotAllowed,
    NotFound,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
#[allow(
    clippy::large_enum_variant,
    reason = "Return the owned message without another allocation on every send."
)]
pub enum ReviseText {
    /// The same message, with the new words, is sending again.
    Queued {
        message: Message,
    },
    Empty,
    TooLong,
    /// The cell may already have the earlier words: only Retry sends them,
    /// unchanged.
    Unknown,
    /// The failed version named is no longer this message's: newer words
    /// were sent since; nothing was replaced.
    Stale,
    /// Not a failed text of mine now: sending, sent, media, a card or ask,
    /// forwarded, deleted or due.
    Unavailable,
    Removed,
    NotAllowed,
    NotFound,
    Failed,
}
