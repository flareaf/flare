//! What each operation can come to, as closed unions a screen renders
//! (docs/guidelines/app.md F3, F6). They serialize to the shapes of
//! app/src/bridge/types.ts: a `status` tag in snake_case, fields in
//! camelCase. The person's own invite has a narrowly scoped display
//! (docs/guidelines/envelopes.md E3).

use serde::{Deserialize, Serialize};

mod calls;
mod card_display;
mod contacts;
mod copies;
mod deletion;
mod drafts;
mod enrollment;
mod event;
mod groups;
mod handles;
mod link;
mod own;
mod profile;
mod report;
mod requests;
mod timeline;

pub use crate::agent_account::outcome::{Approval, PairAnswered, PairApproved, PairOpen};
pub use crate::agents::outcome::{
    AddAgent, AgentBadge, AgentChatSetting, AgentConsentOutcome, AgentRoom, AgentSummary, Agents,
    AiLine, AnswerAsk, AnswerPairing, AskAnswerView, AskView, Audience, ChatAgent, ChatAgents,
    ConnectedApp, Consent, DecidePairing, FileLine, FindPairing, HeldContent, HeldReview, NeedsYou,
    NeedsYouItem, PairingDecision, PairingDetails, PairingView, RemoveAgents, RenewAgent,
    RevokeAgent, Roles, Scope, SendAsk, SetAgentSetting, Tally, Verdict, WithoutAsking,
};
pub use crate::cards::{CardView, SendCard};
pub use crate::device_book::{
    DeviceSummary, Devices, EraseDevice, RelinkDevice, RemoveDevice, StartOver,
};
pub use crate::document::{
    DocumentCopy, DocumentFind, DocumentOpen, DocumentPage, DocumentView, FindHit,
    Kind as DocumentKind, LinkArea, LongFormView, OutlineEntry, SendLongForm,
};
pub use crate::history::{HistoryState, SendHistory};
pub use crate::media::gallery::{MediaAddress, MediaView};
pub use crate::media::index::{ChatLink, ChatMedia, LinkItem, MediaItem, MediaTab};
pub use crate::media::outcome::{
    AttachmentState, AttachmentView, BeginVideoPlayback, CancelMedia, DownloadAttachment,
    EndVideoPlayback, ForwardMedia, MediaBegin, MediaCover, MediaFinish, Network, PlaybackRead,
    PutChunk, SaveAttachment, SendMedia, SetNetwork,
};
pub use crate::media::photos::SetProfilePhoto;
pub use crate::media::storage::{
    ClearMedia, DownloadPrefs, MediaPrefs, MediaPrefsResult, StorageChat, StorageUsage,
};
pub use crate::messages::outcome::{
    DeleteForMe, Edit, Forward, ForwardTarget, ForwardTargets, NotifyLevel, Privacy, React,
    Reaction, ReactionActor, ReactionActors, Reference, ReferenceKind, References, ReplyTo,
    Retract, SetMute, SetNotify, SetPinned, SetPrivacy, SetSaved, SetTimer,
};
pub use crate::search::{SearchHit, SearchOptions, SearchPage, SearchSender, Segment};
pub use crate::text::links::DocumentLocus;
pub use crate::text::links::{LinkTarget, TextLink};
pub use calls::*;
pub use card_display::{CardDetail, CardKind, SetCardCompact};
pub use contacts::*;
pub use copies::{Copies, DismissNudge};
pub use deletion::{DeleteAccount, DeleteStep};
pub use drafts::{
    ChatDraft, CommitDraft, DraftMention, LoadDraft, MentionMarks, ReviseText, StoreDraft,
};
pub use enrollment::{CancelLink, ConfirmLink, LinkInspection, LinkOffer, OfferLink, OpenLink};
pub use event::Event;
pub use groups::*;
pub use handles::*;
pub use link::DeviceOs;
pub use own::{DismissNotice, Notice, NoticeKind, Notices, SharedSettingError};
pub use profile::{CheckHandle, ProfileResult, SetProfile};
pub use report::{Report, ReportDraft};
pub use requests::*;
pub use timeline::*;

/// The result of choosing a server before making this device's keys (F7).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum UseServer {
    Chosen { server: String, cell: String },
    InvalidName,
    NotAServer,
    Unreachable,
    AccountExists,
    Failed,
}

/// The server shown on Welcome and the value to restore when clearing a choice.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum SignupServer {
    Ok {
        server: String,
        default_server: String,
        chosen: bool,
    },
    Failed,
}

/// What the cell reports, or the configured names before it first answers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ServerInfo {
    Known {
        server: String,
        cell: String,
        media: bool,
        calls: bool,
        /// Pairing and renewing agents (docs/guidelines/release.md R7). A
        /// cache saved before the field existed reads as off.
        #[serde(default)]
        agents: bool,
        /// The home's raw link-preview offer, shown by private builds only (release.md R9).
        #[serde(default)]
        link_previews: bool,
        /// The cell's largest attachment in sealed bytes, when it says;
        /// an older cell, or a cache saved before the field, says nothing.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_attachment_bytes: Option<u64>,
    },
    Unreached {
        server: String,
        cell: String,
    },
}

impl ServerInfo {
    pub fn media(&self) -> bool {
        matches!(self, Self::Known { media: true, .. })
    }

    pub fn calls(&self) -> bool {
        matches!(self, Self::Known { calls: true, .. })
    }

    pub fn agents(&self) -> bool {
        matches!(self, Self::Known { agents: true, .. })
    }

    pub fn link_previews(&self) -> bool {
        matches!(self, Self::Known { link_previews, .. } if *link_previews)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Me {
    pub name: String,
    pub server: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AccountState {
    None,
    Locked,
    Unpublished { name: String, server: String },
    Ready { me: Me },
    DeviceAccessLost { me: Me },
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CreateKeys {
    Created,
    Exists,
    Locked,
    InvalidName,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Publish {
    Ready { me: Me },
    Unreachable,
    Refused,
    RateLimited,
    Busy,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LastMessage {
    pub text: String,
    pub at: u64,
    pub mine: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub retracted: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatState {
    Active,
    Leaving,
    Removed,
    Stranded,
}

/// Whether the person can write here, and if not, why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum Composer {
    Open,
    Leaving,
    AdminsOnly,
    Removed,
    NeedsConsent {
        agents: Vec<String>,
    },
    HeldForKeyChange {
        contacts: Vec<String>,
    },
    /// A closed engagement room: kept to read, nothing more sent (A10).
    Closed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatSummary {
    pub state: ChatState,
    pub composer: Composer,
    pub kind: ChatKind,
    pub people: u32,
    pub agents: u32,
    pub contact_id: Option<String>,
    pub verification: Option<Verification>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub key_change_seen: bool,
    pub id: String,
    pub name: Option<String>,
    pub name_from_invite: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_photo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub photo_stamp: Option<String>,
    pub last: Option<LastMessage>,
    pub unread: u32,
    /// An unread visible message names this account as an explicit mention.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unread_mention: bool,
    /// This device keeps an unsent draft for the chat, never its words;
    /// for the person only. Omission means false.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub draft: bool,
    pub timer: Option<u32>,
    pub notify: NotifyLevel,
    /// While a timed mute runs: its deadline in Unix milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mute_until: Option<u64>,
    pub updated_at: u64,
    /// For an engagement room only: this device's part in it and its state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engagement: Option<crate::engagement::EngagementSummary>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Chats {
    Ok { chats: Vec<ChatSummary> },
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Qr {
    pub size: u32,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Invite {
    pub link: String,
    pub name: String,
    pub qr: Qr,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum InviteResult {
    Ok { invite: Invite },
    Unreachable,
    RateLimited,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CodeKind {
    Contact { name: Option<String> },
    Own,
    DeviceLink,
    Engagement,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum Accept {
    Started { chat_id: String },
    Existing { chat_id: String },
    Own,
    Invalid,
    Spent,
    Unreachable,
    RateLimited,
    Failed,
}

/// Asking for a fresh leaf key. Used by core's update schedule, not the bridge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum UpdateKeys {
    Queued,
    NotFound,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionState {
    Online,
    Connecting,
    Offline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Connection {
    pub state: ConnectionState,
}

#[cfg(test)]
mod tests;
