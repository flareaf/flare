//! Message content: group extensions (ARCHITECTURE.md §4, D12;
//! docs/guidelines/envelopes.md E4; roadmap decisions 42, 47). Schemas only.

use serde::Serialize;
use utoipa::ToSchema;

/// A group's shared settings. Not an application message: it lives in the
/// MLS group's own state (extension `0xF1A0`) and changes by commit, so every
/// device holds the same copy and refuses a commit that breaks it. The server
/// never sees it (§7).
#[derive(Serialize, ToSchema)]
pub struct GroupState {
    /// The group's name. Decided (§1: on members' devices only).
    pub name: String,
    /// Inline base64url JPEG, 128 px square and at most 8 KiB decoded, so
    /// every joiner has it without a blob. Changing it needs `change_settings`.
    pub photo: Option<String>,
    /// `allow`, `ask_first` or `forbid`. Decided (§6).
    pub agents: String,
    /// True refuses members whose key is not verified. Decided (§4).
    pub sensitive: bool,
    /// Member keys of the admins: identity keys of their accounts, base64url.
    pub admins: Vec<String>,
    /// `everyone` or `admins`: who may add members (wireframe 11.2).
    pub add_members: String,
    /// True: someone who opens the group's link asks, and an admin adds
    /// them (wireframes 11.3–11.5). False: a device that may add members
    /// adds them unasked. A sensitive group keeps it true. Group links are
    /// deferred past the first release (roadmap decision 20).
    pub link_asks_admins: bool,
    /// `everyone` or `admins`: who may change these settings and the
    /// disappearing timer (wireframe 11.2).
    pub change_settings: String,
    /// `everyone` or `admins`: who may post; everyone may still react.
    /// `admins` makes the group of wireframe 11.6.
    pub send_messages: String,
    /// The agents the admins named to post where `send_messages` is
    /// `admins`: each agent's own key, as its credential names it (not its
    /// sponsor's identity key), base64url (wireframes 11.2, 11.6).
    pub posting_agents: Vec<String>,
    /// Agents answer other agents only when mentioned (wireframe question 20).
    pub agents_answer_people_only: bool,
    /// Exact agent leaf key, base64url, for its private sponsor conversation.
    /// Absent in ordinary groups; immutable once set.
    pub agent_chat: Option<String>,
}

/// A large group's ratchet tree, as the blob a Welcome's GroupInfo names
/// (extension `0xF1A3`). No digest: the tree is bound by MLS's own tree hash,
/// and the blob is made after the GroupInfo. Not an application message.
#[derive(Serialize, ToSchema)]
pub struct TreeBlob {
    pub blob_id: String,
    /// The 32-byte blob encryption key, base64url.
    pub key: String,
    /// Bytes, before encryption.
    pub len: u64,
}
