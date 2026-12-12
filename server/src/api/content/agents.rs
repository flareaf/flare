//! Message content: agents and sponsors (ARCHITECTURE.md §6;
//! docs/guidelines/envelopes.md E1, E4; roadmap decision 24). Schemas only.

use serde::Serialize;
use utoipa::ToSchema;

/// A question with buttons (D10, ThreeSix A9; roadmap decision 10).
#[derive(Serialize, ToSchema)]
pub struct Ask {
    pub question: String,
    /// Two to four options.
    pub options: Vec<String>,
}

/// A tap on an ask. Decided (§6). In a group every member's answer is
/// visible (wireframe question 3).
#[derive(Serialize, ToSchema)]
pub struct AskAnswer {
    pub ask: String,
    /// Index into the ask's options.
    pub option: u32,
}

/// An agent's host to its sponsor, in their one-to-one: "this agent wants
/// to send this, there". Decided (§6 "Where it may send"). The sponsor's
/// app shows it whole (wireframe 5.8).
#[derive(Serialize, ToSchema)]
pub struct HeldSend {
    pub send_id: String,
    /// The conversation's MLS group id, base64url.
    pub conversation: String,
    /// A `text`, `ask` or `media` content, or a private `{ "kind": "file_draft",
    /// "name": string, "media_type": string, "size": integer, "caption"?: string }`
    /// preview. The size is in plaintext bytes (at most 16 MiB). A file draft has
    /// no file bytes, blob id, key or digest; only the approved send carries a
    /// real `media` attachment.
    pub content: serde_json::Value,
}

/// The sponsor's answer to a held send: "Send" or "Don't send". Decided
/// (§6). "For 1 hour" and "From now on" under it (wireframe 5.8) are an
/// `AgentSetting` sent with it; "Not yet" sends none.
#[derive(Serialize, ToSchema)]
pub struct SendVerdict {
    pub send_id: String,
    pub send: bool,
}

/// The sponsor to its agent's host, in their one-to-one: how the agent
/// behaves in one conversation. The host keeps and enforces it; the server
/// never sees it. Set where the agent is added (wireframe 4.6), on its
/// detail (5.7, 8.1) and under a held send (5.8).
#[derive(Serialize, ToSchema)]
pub struct AgentSetting {
    /// The conversation's MLS group id, base64url.
    pub conversation: String,
    /// The tick of §6: sends to this conversation do not wait for the
    /// sponsor. Decided (§6 "Where it may send").
    pub send_without_asking: bool,
    /// RFC 3339, UTC, no fraction. The tick ends by itself then: "For 1 hour".
    /// Absent: "From now on", until the sponsor switches it off.
    pub without_asking_until: Option<String>,
    /// True hands the agent's software only the messages that mention it:
    /// "Only when mentioned" (wireframe question 19).
    pub mentions_only: bool,
}

/// A member's "Allow" or "Refuse" for one agent in this conversation.
/// While "ask first" decides (wireframes 4.7, 2.10) every member sees it.
/// It is also that member's own consent (4.8, 4.9): until it says `allow`,
/// their devices send nothing else into a conversation holding the agent,
/// and "Stop allowing" is this with `allow` false. The question itself is
/// the authenticated MLS proposal or commit that adds the agent.
#[derive(Serialize, ToSchema)]
pub struct AgentConsent {
    /// The agent's key, base64url, as its leaf names it; the same across a
    /// renewal or a second proposal.
    pub agent: String,
    pub allow: bool,
}

/// A private disclosure for an already authenticated MLS Add proposal.
/// A recipient needs both pieces, bound to the same person, leaf and epoch.
#[derive(Serialize, ToSchema)]
pub struct AgentOffer {
    /// Exact prospective agent key, base64url.
    pub agent: String,
    /// SHA-256 of the canonical TLS KeyPackage bytes, base64url.
    pub package_digest: String,
    /// Exact sponsor-signed agent card, base64url.
    pub card: String,
    /// Authenticated MLS epoch of the matching proposal.
    pub epoch: u64,
}

/// An agent's "working" line (wireframe question 24). It has no text field.
#[derive(Serialize, ToSchema)]
pub struct AgentStatus {
    pub working: bool,
    /// In the sponsor's one-to-one only: an object reports the app, null
    /// confirms sign-out, and omission leaves the app line unchanged.
    pub app: Option<AppStatus>,
}

/// The app behind an HTTP agent.
#[derive(Serialize, ToSchema)]
pub struct AppStatus {
    /// The host of the app's proven `client_id`, such as `claude.ai`.
    pub client: String,
    /// Last use, RFC 3339.
    pub last_used: String,
}

/// The sponsor to an HTTP agent host, in their one-to-one: end every token
/// the host issued to an app. The agent stays in its chats.
#[derive(Serialize, ToSchema)]
pub struct AppSignOut {}

/// The sponsor to its agent's host, in their one-to-one: renew the
/// credential and card. The host updates its leaf in every group.
#[derive(Serialize, ToSchema)]
pub struct AgentRenewal {
    /// The 142-byte kind-2 credential envelope, base64url.
    pub credential: String,
    /// The signed AgentCard extension bytes, base64url.
    pub card: String,
}

/// The sponsor-signed JSON carried in encrypted GroupContext `0xF1A5`, never in a
/// public KeyPackage. Members bind it to the exact authenticated leaf (E4).
#[derive(Serialize, ToSchema)]
pub struct AgentCard {
    pub v: u8,
    /// The leaf signature key, base64url.
    pub agent_key: String,
    /// The sponsor's identity key, base64url.
    pub sponsor: String,
    pub label: String,
    pub host: String,
    pub ai: AiLine,
    pub roles: Vec<Role>,
    /// The conversations the agent may join.
    pub chats: Vec<String>,
    /// Expiry in Unix seconds.
    pub expires_at: u64,
}

/// The AI the agent sends what it reads to.
#[derive(Serialize, ToSchema)]
pub struct AiLine {
    pub name: String,
    pub vendor: String,
    pub proven_url: Option<String>,
}

/// An operation the sponsor allows the agent to perform.
#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Read,
    Send,
    React,
    Ask,
    SendFiles,
}
