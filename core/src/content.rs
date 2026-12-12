//! What travels inside the encryption: one JSON object per MLS application
//! message, of a kind documented in server/src/api/content/mod.rs, with an
//! id, a send time and an optional text format added around it
//! (ARCHITECTURE.md §1, D10; docs/guidelines/envelopes.md E1, E6). OpenMLS
//! pads the ciphertext.

use serde::{Deserialize, Serialize};

mod engagement;
mod format;
mod keylog;
mod media;
mod own;
pub use crate::history::pointer::{HistoryBlob, HistoryPointer, HistoryReceipt};
pub use engagement::{EngagementReady, EngagementRefused, EngagementRequest};
pub use keylog::{
    ContactHandleFrame, ContactHandleProof, ContactHandleStatus, HandleActFrame, HandleActKind,
};
pub use media::{Attachment, DocumentMeta, Media};
pub use own::{AccountNotice, Sync, SyncBlock, SyncContact, SyncRead, SyncSetting};

pub const VERSION: u8 = 1;

/// Private facts shown only alongside their exact authenticated MLS Add proposal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentOffer {
    pub agent: String,
    pub package_digest: String,
    pub card: String,
    pub epoch: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppStatus {
    pub client: String,
    pub last_used: String,
}

/// No field leaves the app line unchanged; explicit null confirms sign-out.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum AppReport {
    #[default]
    Unchanged,
    SignedOut,
    Connected(AppStatus),
}

impl AppReport {
    fn unchanged(&self) -> bool {
        matches!(self, Self::Unchanged)
    }
}

impl Serialize for AppReport {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Connected(app) => app.serialize(serializer),
            Self::Unchanged | Self::SignedOut => serializer.serialize_none(),
        }
    }
}

impl<'de> Deserialize<'de> for AppReport {
    fn deserialize<D: serde::Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
        Ok(Option::<AppStatus>::deserialize(decoder)?.map_or(Self::SignedOut, Self::Connected))
    }
}

/// A name and an independently versioned photo, inside the authenticated conversation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub name: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub versioned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub photo: Option<Box<Attachment>>,
    /// A stamp with no pointer clears the photo; absence is a name-only announcement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub photo_stamp: Option<crate::media::photos::PhotoStamp>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallStep {
    Offer,
    Answer,
    Candidate,
    Hangup,
}

/// Private signaling, including the exact offer and destination signing subject.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallFrame {
    pub call_id: String,
    pub offer_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    pub step: CallStep,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<String>,
}

impl std::fmt::Debug for CallFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CallFrame")
    }
}

/// The kinds this release reads and writes. A kind it does not know is kept
/// as `Unsupported` and never shown as text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Body {
    Text {
        body: String,
        #[serde(default)]
        reply_to: Option<String>,
        #[serde(default)]
        mentions: Vec<String>,
        #[serde(default)]
        forwarded: bool,
    },
    Reaction {
        target: String,
        emoji: String,
        #[serde(default)]
        remove: bool,
    },
    Media(Media),
    ContactCard {
        name: String,
        #[serde(default)]
        contact_token: Option<String>,
    },
    Ask {
        question: String,
        options: Vec<String>,
    },
    AskAnswer {
        ask: String,
        option: u32,
    },
    HeldSend {
        send_id: String,
        conversation: String,
        content: serde_json::Value,
    },
    SendVerdict {
        send_id: String,
        send: bool,
    },
    AgentSetting {
        conversation: String,
        send_without_asking: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        without_asking_until: Option<String>,
        #[serde(default)]
        mentions_only: bool,
    },
    AgentStatus {
        working: bool,
        #[serde(default, skip_serializing_if = "AppReport::unchanged")]
        app: AppReport,
    },
    /// A device of the sponsor ends the app's grants without removing the agent.
    AppSignOut {},
    Profile(Profile),
    /// A token minted for the one person this chat is with.
    Reach {
        contact_token: String,
        #[serde(default, skip_serializing_if = "is_zero")]
        generation: u64,
    },
    /// The sending leaf's own routing reference in a pre-F1 direct chat.
    DeliveryRef {
        member_ref: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pair: Option<String>,
    },
    AccountNotice(AccountNotice),
    AgentOffer(AgentOffer),
    AgentConsent {
        agent: String,
        allow: bool,
    },
    /// Sent only in the authenticated sponsor–agent conversation.
    AgentRenewal {
        credential: String,
        card: String,
    },
    Sync(Sync),
    History(HistoryPointer),
    HistoryReceipt(HistoryReceipt),
    /// Between authenticated devices of the same account (D5).
    DeleteForMe {
        targets: Vec<String>,
    },
    Edit {
        target: String,
        body: String,
    },
    Retract {
        targets: Vec<String>,
    },
    /// A shared pin or unpin of one message in this chat: the target's id
    /// and the desired state, never a copy of what it points at (E1).
    Pin {
        target: String,
        pinned: bool,
    },
    Receipt {
        read_through: String,
    },
    Timer {
        #[serde(default)]
        seconds: Option<u32>,
    },
    CallSignal(CallFrame),
    /// Agent to sponsor, in the sponsor room only (A9).
    EngagementRequest(EngagementRequest),
    /// Sponsor to agent, in the sponsor room only.
    EngagementReady(EngagementReady),
    /// Sponsor to agent, in the sponsor room only.
    EngagementRefused(EngagementRefused),
    /// The person is done, in the engagement room (A10).
    EngagementDone {},
    #[serde(other)]
    Unsupported,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// Read by the reader in `format.rs`, which is the derived one except for
/// `text_format` and `review_of` (E6).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Envelope {
    pub v: u8,
    /// The sender's stable id for this item: 16 bytes, base64url.
    pub id: String,
    /// The sender's clock, unix milliseconds.
    pub sent_at: u64,
    /// E6: the grammar a text, edit or caption was written in; absent for
    /// every other kind. Read tolerantly: a value this release does not
    /// know, or a marker given twice, is kept as unknown and never loses
    /// the body.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_format: Option<u8>,
    /// Beside a `media` body only: the agent's held send whose exact file
    /// this is, sent first to its sponsor to open before approving
    /// (ARCHITECTURE.md §6). On the wire it sits among the media fields,
    /// which older readers ignore; anything but one string is absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_of: Option<String>,
    /// Beside a `text` body only, in the private build only: the sender's
    /// approved snapshot of one of its links (docs/guidelines/envelopes.md
    /// E11). On the wire it sits among the text's fields, which every
    /// other reader ignores; a value this build cannot read is absent.
    #[cfg(feature = "private-link-previews")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) link_preview: Option<crate::previews::snapshot::LinkPreview>,
    #[serde(flatten)]
    pub body: Body,
}

impl Envelope {
    pub fn new(id: String, sent_at: u64, body: Body) -> Envelope {
        Envelope {
            v: VERSION,
            id,
            sent_at,
            text_format: None,
            review_of: None,
            #[cfg(feature = "private-link-previews")]
            link_preview: None,
            body,
        }
    }

    /// This media envelope as the review copy of the held send `send_id`.
    pub(crate) fn reviewing(self, send_id: &str) -> Envelope {
        Envelope {
            review_of: Some(send_id.to_owned()),
            ..self
        }
    }

    /// This envelope marked with `format`; `None` sends no marker.
    pub fn with_format(self, format: Option<crate::text::format::TextFormat>) -> Envelope {
        Envelope {
            text_format: format.map(u8::from),
            ..self
        }
    }

    /// This text envelope carrying `preview` (E11).
    #[cfg(feature = "private-link-previews")]
    pub(crate) fn with_link_preview(
        self,
        preview: crate::previews::snapshot::LinkPreview,
    ) -> Envelope {
        Envelope {
            link_preview: Some(preview),
            ..self
        }
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>, serde_json::Error> {
        serde_json::to_vec(self)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Envelope, serde_json::Error> {
        serde_json::from_slice(bytes)
    }
}

#[cfg(test)]
mod tests;
