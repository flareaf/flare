//! Message action results (app.md F3, F6; envelopes.md E3).

use serde::{Deserialize, Serialize};

use crate::outcome::{ChatSummary, Message, Sender};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplyTo {
    pub id: String,
    pub author: Option<String>,
    pub mine: bool,
    pub text: Option<String>,
    pub retracted: bool,
    /// The quoted text's own content version (one of this device's texts),
    /// so an older copy of the quote never replaces newer words.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_version: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Reaction {
    pub emoji: String,
    pub count: u32,
    pub mine: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
#[allow(
    clippy::large_enum_variant,
    reason = "Repaint one owned message without a separate allocation."
)]
pub enum React {
    Ok { message: Message },
    NotFound,
    Invalid,
    Failed,
}

/// One member who reacted, by the historical label this chat knows them by:
/// an agent carries its badge, and `mine` marks this account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ReactionActor {
    #[serde(flatten)]
    pub sender: Sender,
    pub mine: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ReactionActors {
    /// Oldest reaction first; `next_cursor` continues after this page.
    Ok {
        actors: Vec<ReactionActor>,
        next_cursor: Option<String>,
    },
    /// The message is missing, deleted for me or everyone, or expired.
    Unavailable,
    /// The chat is not one this person can open.
    NotFound,
    /// Not a reaction emoji, or a cursor this command never issued.
    Invalid,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ForwardTargets {
    Ok { targets: Vec<ForwardTarget> },
    NotFound,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ForwardTarget {
    pub chat: ChatSummary,
    pub agents: Vec<String>,
    pub allowed: bool,
    pub timer: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum Forward {
    Sent { count: u32 },
    NotAllowed { chat_id: String },
    NotFound,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DeleteForMe {
    Deleted { count: u32 },
    NotFound,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
#[allow(
    clippy::large_enum_variant,
    reason = "Repaint one owned message without another allocation."
)]
pub enum Edit {
    Ok { message: Message },
    Empty,
    TooLong,
    TooLate,
    NotFound,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Retract {
    Ok { count: u32 },
    TooLate,
    NotFound,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum Privacy {
    Ok {
        read_receipts: bool,
        disappearing: Option<u32>,
        new_group_agents: crate::mls::AgentPolicy,
    },
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SetPrivacy {
    Ok,
    Invalid,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
#[allow(
    clippy::large_enum_variant,
    reason = "Return one updated chat without a separate allocation."
)]
pub enum SetTimer {
    Ok { chat: ChatSummary },
    NotAllowed,
    Invalid,
    NotFound,
    Failed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotifyLevel {
    #[default]
    All,
    Mentions,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SetNotify {
    Ok,
    NotFound,
    Failed,
}

/// A timed mute of one chat's alerts on my devices; the base level stays.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SetMute {
    Ok,
    /// A deadline already past, or further ahead than a mute may run.
    Invalid,
    NotFound,
    Failed,
}

/// A save that only this device keeps and never sends anywhere.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SetSaved {
    Ok {
        saved: bool,
    },
    /// The message is missing, deleted for me or everyone, or expired.
    Unavailable,
    /// The chat is not one this person can open.
    NotFound,
    Failed,
}

/// A pin everyone in the chat sees. Repeating the current state sends nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SetPinned {
    Ok {
        pinned: bool,
    },
    /// Only a person who may post here now may pin: never an agent, a reader
    /// of an admins-only room, a chat that is not active or a chat with an
    /// agent's sponsor.
    NotAllowed,
    /// The chat waits on a member's consent to an agent or a changed safety
    /// number; nothing was queued.
    Held,
    /// The message is missing, deleted, not yet sent or expired.
    Unavailable,
    NotFound,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReferenceKind {
    /// Saved on this device only.
    Saved,
    /// Pinned for everyone in its chat.
    Pinned,
}

/// One saved or pinned message, as it stands now: no copy of it is kept.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Reference {
    pub chat_id: String,
    pub message_id: String,
    /// When it was saved here, or the accepted stamp of its pin.
    pub at: u64,
    pub message: Message,
    /// Who pinned it, as this chat knows them; absent for a save.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned_by: Option<ReactionActor>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum References {
    /// Newest first; `next_cursor` continues after this page.
    Ok {
        references: Vec<Reference>,
        next_cursor: Option<String>,
    },
    /// A named chat this person cannot open, or an agent's session.
    NotFound,
    /// A cursor that is not a well-formed position in this list and scope.
    Invalid,
    Failed,
}
