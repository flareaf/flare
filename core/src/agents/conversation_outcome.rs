//! Presentation for asking, allowing and removing agents in a conversation
//! (ARCHITECTURE.md §6; docs/guidelines/app.md F2, F3, F6; wireframes 4.5–4.9).

use serde::Serialize;

use super::outcome::{AgentChatSetting, AiLine};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AddAgent {
    Added,
    Queued,
    Proposed,
    Refused,
    NotSponsor,
    NotInCard,
    Forbidden,
    NoSuchAgent,
    NoSuchChat,
    NoPackage,
    Outdated,
    NotAllowed,
    Full,
    Unreachable,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RemoveAgents {
    Removed,
    Queued,
    NotAllowed,
    NoSuchChat,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AgentConsentOutcome {
    Sent,
    NoSuchAgent,
    NoSuchChat,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Consent {
    Allowed,
    NotYet,
    Refused,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Tally {
    pub allow: u32,
    pub refuse: u32,
    pub voters: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentBadge {
    /// Opaque member id of the authenticated key, never the key itself.
    pub member_id: String,
    /// A server id is known only for this account's own agents.
    pub agent_id: Option<String>,
    pub label: String,
    pub ai: Option<AiLine>,
    pub sponsor_name: Option<String>,
    pub sponsor_is_me: bool,
    pub host: Option<String>,
    pub expires_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatAgent {
    #[serde(flatten)]
    pub badge: AgentBadge,
    pub present: bool,
    /// The join this device observed in its live timeline, in Unix millis.
    pub joined_at: Option<u64>,
    pub can_vote: bool,
    pub can_remove: bool,
    pub mine: Consent,
    pub tally: Tally,
    pub working: bool,
    /// Only the sponsor sees the setting they sent to their own host.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub setting: Option<AgentChatSetting>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ChatAgents {
    List { agents: Vec<ChatAgent> },
    NoSuchChat,
    Failed,
}
