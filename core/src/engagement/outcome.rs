//! What the engagement operations answer, for the app's bridge: the
//! sponsor's, and the person's who opened a link
//! (docs/guidelines/app.md F2, F3; docs/guidelines/agents.md A8, A9;
//! docs/guidelines/envelopes.md E7, E8).

use serde::{Deserialize, Serialize};

use crate::agents::outcome::{AiLine, LanderPreview};

/// An agent's request waiting for the sponsor (A9).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingEngagement {
    pub request_id: String,
    pub agent_id: String,
    pub agent_label: String,
    /// The sponsor room the request came in.
    pub chat_id: String,
    pub lander: LanderPreview,
    pub at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PendingEngagements {
    List { items: Vec<PendingEngagement> },
    Failed,
}

/// What the sponsor changed on the confirm screen. Everything else in the
/// lander comes from the request, the agent's card and the account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EngagementEdits {
    pub title: String,
    pub purpose: String,
    pub opener: String,
    pub reply_without_asking: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ConfirmEngagement {
    /// The room exists and the agent is being added; the link reaches the
    /// agent once it is in the room. `link` is for showing the sponsor.
    Started {
        chat_id: String,
        link: String,
    },
    /// No such pending request, or its agent is gone or revoked.
    Gone,
    /// The edited lander is not one (T1, T2, E8 limits).
    Invalid,
    /// The agent has no package to be added with.
    NoPackage,
    Unreachable,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RefuseEngagement {
    Sent,
    Gone,
    Failed,
}

/// What a link offers, before the person chooses (E8). Every name and text
/// is drawn as text. Nothing here is the link's secret or key (F2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EngagementPreview {
    pub sponsor_name: String,
    /// The sponsor's key checked against the key log (E8, K6); until then,
    /// and with no account to check it from, the name is what the link says.
    pub sponsor_verified: bool,
    /// The sponsor's handle, when they are a contact with a proved one.
    pub handle: Option<String>,
    pub agent_label: String,
    pub ai: AiLine,
    pub title: String,
    pub purpose: String,
    pub opener: String,
    /// `None` for plain text, `Some(1)` for format v1 (text.md T5).
    pub opener_format: Option<u8>,
    /// Unix seconds: the link works until then.
    pub expires_at: u64,
    /// `None` when anyone may accept; otherwise whether this account is the
    /// one person who may (`false` too with no account yet).
    pub recipient_is_me: Option<bool>,
}

/// What a link offered, as its sponsor signed it (E8), kept as the first
/// line of the room it joined: drawn as text, never markup;
/// `opener_format` as text.md T5 names it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenerText {
    pub title: String,
    pub opener: String,
    pub opener_format: Option<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum OpenEngagement {
    Ready {
        preview: Box<EngagementPreview>,
    },
    /// Taken, declined, withdrawn, closed or expired.
    Gone,
    /// Not an engagement link, or what it opens does not check (E7–E9).
    Invalid,
    Unreachable,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum AcceptEngagement {
    /// A member of the room, its agent allowed (Q31).
    Joined {
        chat_id: String,
    },
    /// Accepting needs an account: make one, then accept again.
    NoAccount,
    /// The link is for another person's account.
    NotForYou,
    Gone,
    Invalid,
    Unreachable,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DeclineEngagement {
    Declined,
    /// Already taken, declined, withdrawn or expired.
    Gone,
    Invalid,
    Unreachable,
    Failed,
}

/// A side of an engagement that can be done (A10): the person who joined,
/// or the sponsor's side, which the sponsor or the agent speaks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EngagementSide {
    Sponsor,
    Client,
}

/// This device's part in an engagement.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EngagementRole {
    Sponsor,
    Client,
    Agent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EngagementStage {
    /// The seat is not taken yet.
    Open,
    Joined,
    /// Read-only: the agent is gone and no one sends (A10).
    Closed,
}

/// An engagement room's place in its life, on its chat summary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EngagementSummary {
    pub role: EngagementRole,
    pub state: EngagementStage,
    pub done_by: Vec<EngagementSide>,
    /// Unix seconds: the room closes then if it is still open; zero when
    /// this device does not know yet.
    pub closes_at: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum EngagementDone {
    /// This side's Done is on its way; it was already sent if it was done.
    Sent,
    /// Not an engagement room this device is in.
    NotFound,
    Closed,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CloseEngagement {
    /// The close commit is on its way, or the room is closed already.
    Queued,
    /// Only the sponsor closes before both sides are done or time is up.
    NotAllowed,
    NotFound,
    Failed,
}
