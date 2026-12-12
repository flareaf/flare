//! Asks and sponsor decisions as local presentation (ARCHITECTURE.md §6;
//! docs/guidelines/app.md F3, F6; docs/guidelines/envelopes.md E3, E4).

use serde::{Deserialize, Serialize};

use crate::outcome::Message;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WithoutAsking {
    NotYet,
    OneHour,
    FromNowOn,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileLine {
    pub name: String,
    pub media_type: String,
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HeldContent {
    Text {
        body: String,
        chars: u32,
        links: u32,
    },
    Ask {
        question: String,
        options: Vec<String>,
    },
    Media {
        files: Vec<FileLine>,
        caption: Option<String>,
    },
}

/// The sponsor's review copy of a held file: an ordinary message in the
/// agent's private room, opened through the attachment's own renderer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeldReview {
    pub chat_id: String,
    pub message_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum NeedsYouItem {
    HeldSend {
        send_id: String,
        agent_id: String,
        agent_label: String,
        chat_id: String,
        chat_name: Option<String>,
        content: HeldContent,
        at: u64,
        /// Where the exact file of a held file send opens, when its agent
        /// sent the review copy; absent for an older host, or anything else.
        #[serde(skip_serializing_if = "Option::is_none")]
        review: Option<HeldReview>,
    },
    Ask {
        ask_id: String,
        chat_id: String,
        from_name: Option<String>,
        from_agent: bool,
        question: String,
        options: Vec<String>,
        at: u64,
    },
    /// The agent asks for an engagement (A9). Review opens the confirm
    /// screen on this device: confirming signs, so never from a lock screen.
    Engagement {
        request_id: String,
        agent_id: String,
        agent_label: String,
        /// The sponsor room the request came in.
        chat_id: String,
        lander: LanderPreview,
        at: u64,
    },
}

impl NeedsYouItem {
    pub fn chat_id(&self) -> &str {
        match self {
            Self::HeldSend { chat_id, .. }
            | Self::Ask { chat_id, .. }
            | Self::Engagement { chat_id, .. } => chat_id,
        }
    }
}

/// What the agent proposed to show the person it engages, as plain text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LanderPreview {
    pub title: String,
    pub purpose: String,
    pub opener: String,
    pub opener_format: Option<u8>,
    pub recipient: Option<String>,
    pub lifetime_days: u8,
    pub reply_without_asking: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum NeedsYou {
    List { items: Vec<NeedsYouItem> },
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
#[allow(
    clippy::large_enum_variant,
    reason = "One queued ask is returned by value without a separate message allocation."
)]
pub enum SendAsk {
    Queued { message: Message },
    Invalid,
    NotFound,
    HeldForAgent,
    NotAllowed,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AnswerAsk {
    Sent,
    Gone,
    NotAllowed,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Verdict {
    Sent,
    Gone,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentChatSetting {
    pub send_without_asking: bool,
    pub without_asking_until: Option<u64>,
    pub mentions_only: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SetAgentSetting {
    Sent,
    NoSuchAgent,
    NotInCard,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AskAnswerView {
    pub name: Option<String>,
    pub option: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AskView {
    pub ask_id: String,
    pub question: String,
    pub options: Vec<String>,
    pub audience: Audience,
    pub answers: Vec<AskAnswerView>,
    pub mine: Option<u32>,
    /// This device's choice for the tally, present only while it may be
    /// minimized: someone else's group question this person answered and
    /// the chat confirmed (docs/guidelines/app.md F3).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<crate::outcome::CardDetail>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Audience {
    You,
    Group,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectedApp {
    pub client: String,
    pub last_used: u64,
}
