//! Sponsor-side presentation for agent operations. The bridge never gets
//! pairing keys, codes from the other role, or signed cards (app.md F3, F6;
//! ARCHITECTURE.md §6; docs/guidelines/agents.md A3–A5).

use serde::{Deserialize, Serialize};

pub use super::activity_outcome::*;
pub use super::conversation_outcome::*;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum FindPairing {
    Found { pairing_id: String },
    NoAgentWaiting,
    Invalid,
    RateLimited,
    Unreachable,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AnswerPairing {
    Answered,
    AlreadyAnswered,
    Ended,
    RateLimited,
    Unreachable,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AiLine {
    pub name: String,
    pub vendor: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingView {
    pub check_words: [&'static str; 3],
    pub label: String,
    pub machine: String,
    pub os: String,
    pub proven_url: Option<String>,
    pub ai: Option<AiLine>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PairingDetails {
    Ready { view: PairingView },
    Waiting,
    Mismatch,
    Ended,
    RateLimited,
    Unreachable,
    Failed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Roles {
    pub read: bool,
    pub send: bool,
    pub react: bool,
    pub ask: bool,
    pub send_files: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Scope {
    pub label: String,
    pub ai: AiLine,
    pub roles: Roles,
    pub chats: Vec<String>,
    pub days: u8,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PairingDecision {
    Approve(Scope),
    Refuse,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum DecidePairing {
    Approved {
        agent_id: String,
        chat_id: Option<String>,
    },
    /// Durable consent is saved; the cell's decision has not been reconciled.
    Confirming,
    Refused,
    TooManyAgents,
    NotInScope,
    Invalid,
    Ended,
    RateLimited,
    Unreachable,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentRoom {
    pub chat_id: String,
    /// An active member with this agent's exact local identity, not just signed scope.
    pub present: bool,
    pub name: Option<String>,
    pub setting: Option<AgentChatSetting>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSummary {
    pub agent_id: String,
    pub chat_id: Option<String>,
    pub label: String,
    pub ai: Option<AiLine>,
    pub proven_url: Option<String>,
    pub host: Option<String>,
    pub roles: Roles,
    pub chats: Vec<AgentRoom>,
    /// Unix seconds, from the local credential record.
    pub created_at: u64,
    /// Unix seconds, shared with the cell's credential end.
    pub expires_at: i64,
    pub last_seen_at: Option<i64>,
    pub revoked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<ConnectedApp>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Agents {
    List { agents: Vec<AgentSummary> },
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum RenewAgent {
    Renewed { expires_at: i64 },
    NotExtended { expires_at: i64 },
    NoSuchAgent,
    Unreachable,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum RevokeAgent {
    Revoked { chats_left: u32 },
    NoSuchAgent,
    Unreachable,
    Failed,
}
