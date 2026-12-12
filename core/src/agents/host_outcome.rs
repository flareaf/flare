//! Local host tool outcomes; the CLI wraps externally controlled text before
//! serialization (ARCHITECTURE.md §6; docs/guidelines/app.md F4, envelopes.md E3).

use crate::agent_card::Role;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostEnded {
    Revoked,
    Expired,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostError {
    NoSuchChat,
    NoSuchMessage,
    NoAttachment,
    /// Over a limit; for a file, `max` is the largest plain size that fits.
    TooLarge {
        max: Option<u64>,
    },
    NotAllowed,
    Unavailable,
    /// As many files as a host may stage are unsettled already.
    Busy,
    /// A transfer stalled or ran out of time; the same call resumes it.
    Interrupted,
    /// The file changed size while it was being sealed.
    FileRefused,
    Ended(HostEnded),
}

pub type HostRead<T> = Result<T, HostError>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostSend {
    Sent {
        message_id: String,
    },
    Held {
        send_id: String,
    },
    HeldAsk {
        send_id: String,
        ask_id: String,
    },
    /// A direct file still uploading at the deadline: its outcome comes as
    /// a verdict under `send_id`, never a second send.
    Sending {
        send_id: String,
    },
    Status,
    NoMedia,
    Refused,
    Failed(HostError),
}

pub struct HostConversation {
    pub chat_id: String,
    pub title: String,
    pub people: u32,
    pub agents: u32,
    pub with_sponsor: bool,
    pub roles: Vec<Role>,
    pub send_without_asking: bool,
    pub mentions_only: bool,
}

pub struct HostSender {
    pub member_id: String,
    pub name: String,
    pub agent: bool,
    pub sponsor: Option<String>,
}

pub struct HostMessage {
    pub message_id: String,
    pub chat_id: String,
    pub sender: HostSender,
    pub sent_at: u64,
    pub text: Option<String>,
    pub reply_to: Option<String>,
    pub mentions_me: bool,
    pub attachments: Vec<HostFile>,
    pub answer: Option<(String, String)>,
    pub verdict: Option<(String, bool)>,
    /// One step in the life of an engagement this agent asked for (A8–A10).
    pub engagement: Option<HostEngagementEvent>,
    /// With a host's own receipt that did not send, why, when it knows:
    /// `TooLarge { max }` when a cell refused the file's size.
    pub reason: Option<HostError>,
    /// The text's grammar marker of its current revision (text.md T5).
    pub text_format: Option<u8>,
    /// A long form: `text` is only its opening; this file holds the whole
    /// (envelopes.md E10).
    pub long_form: Option<HostLongForm>,
    pub order: i64,
}

/// Where an engagement this agent asked for has got to. Each reaches the
/// host once, in this order as far as it goes: `Ready` or `Refused`; then
/// `Joined`, or `Declined` or `Expired`; `Done` when the person is done;
/// `Closed` last.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostEngagementState {
    Ready,
    Refused,
    Joined,
    Declined,
    Expired,
    Done,
    Closed,
}

impl HostEngagementState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Refused => "refused",
            Self::Joined => "joined",
            Self::Declined => "declined",
            Self::Expired => "expired",
            Self::Done => "done",
            Self::Closed => "closed",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "ready" => Self::Ready,
            "refused" => Self::Refused,
            "joined" => Self::Joined,
            "declined" => Self::Declined,
            "expired" => Self::Expired,
            "done" => Self::Done,
            "closed" => Self::Closed,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostEngagementEvent {
    /// The engagement's id: what `host_engagement_create` returned.
    pub id: String,
    pub state: HostEngagementState,
    /// With `Ready`: the invite link to hand to the sponsor.
    pub link: Option<String>,
    /// With `Joined` and `Done`: the person's display name, as they set it.
    /// Third-party text: the CLI wraps it as untrusted.
    pub by: Option<String>,
}

/// What asking for an engagement came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostCreate {
    /// The request is on its way to the sponsor; events follow under this id.
    Requested {
        engagement_id: String,
    },
    /// A text, the lifetime or the format is outside what a lander holds.
    Invalid,
    /// No account holds the recipient's handle, or it could not be proved.
    NoRecipient,
    Failed(HostError),
}

/// An engagement this agent asked for, as it stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostEngagement {
    pub id: String,
    pub title: String,
    /// `None` while the sponsor has not answered.
    pub state: Option<HostEngagementState>,
    /// The engagement room, once this host is in it.
    pub chat_id: Option<String>,
    /// While the seat is open: the invite link.
    pub link: Option<String>,
    /// Unix seconds.
    pub opened_at: u64,
    /// Unix seconds; `None` until known.
    pub closes_at: Option<u64>,
}

/// What marking this agent's side of an engagement done came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostClose {
    /// The Done is on its way, or was sent already.
    Sent,
    /// The room is closed already.
    Closed,
    /// The sponsor has not opened a room for it yet.
    NotReady,
    /// This agent asked for no engagement with that id.
    NotFound,
    Failed(HostError),
}

pub struct HostFile {
    pub index: u32,
    pub name: String,
    pub media_type: String,
    pub size: u64,
    /// What the file is to a reader, from its type and long-form claim.
    pub kind: HostKind,
    /// A PDF's page count, as its sender's core counted it.
    pub pages: Option<u32>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration_ms: Option<u32>,
    /// An image's description: the sender's own text.
    pub description: Option<String>,
}

/// What an attachment is to an agent: its kind by media type alone, and a
/// long form only by its sender's claim on a long-form message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostKind {
    LongForm,
    Markdown,
    Pdf,
    Docx,
    Text,
    Image,
    Video,
    Audio,
    File,
}

impl HostKind {
    pub fn of(media_type: &str, long_form: bool) -> Self {
        let media_type = media_type.to_ascii_lowercase();
        let media_type = media_type.split(';').next().unwrap_or_default().trim();
        match crate::document::Kind::of(media_type) {
            Some(crate::document::Kind::Markdown) if long_form => Self::LongForm,
            Some(crate::document::Kind::Markdown) => Self::Markdown,
            Some(crate::document::Kind::Pdf) => Self::Pdf,
            Some(crate::document::Kind::Docx) => Self::Docx,
            None if media_type.starts_with("text/") || media_type == "application/json" => {
                Self::Text
            }
            None if media_type.starts_with("image/") => Self::Image,
            None if media_type.starts_with("video/") => Self::Video,
            None if media_type.starts_with("audio/") => Self::Audio,
            None => Self::File,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LongForm => "long_form",
            Self::Markdown => "markdown",
            Self::Pdf => "pdf",
            Self::Docx => "docx",
            Self::Text => "text",
            Self::Image => "image",
            Self::Video => "video",
            Self::Audio => "audio",
            Self::File => "file",
        }
    }
}

/// A long form's one file: where its whole source is read from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostLongForm {
    pub index: u32,
    pub size: u64,
}

/// The harness a stdio process serves: the one consumer of its receipts.
/// Over HTTP each OAuth token family is a consumer of its own.
pub const STDIO_CONSUMER: &str = "stdio";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostCursor {
    pub message: i64,
    pub activity: i64,
    /// Engagement events, whose position outlives the process
    /// (`Core::host_engagements_seen`).
    pub engagement: i64,
    /// This host's own receipts for its sends (`HostMessage::verdict` from
    /// the agent itself), kept until handed out
    /// (`Core::host_receipts_seen`); a fresh process starts from 0.
    pub receipt: i64,
}

/// Where one file a host sends comes from. It is read once, sealed into a
/// staged file, and never held whole in memory past the call.
pub enum HostSource {
    /// An open regular file and the size it had when opened: a file that
    /// grows or shrinks while it is sealed is refused.
    File(std::fs::File, u64),
    /// Bytes the harness sent inline.
    Bytes(Vec<u8>),
}

impl HostSource {
    pub fn len(&self) -> u64 {
        match self {
            Self::File(_, size) => *size,
            Self::Bytes(bytes) => bytes.len() as u64,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// One file to send: its name, type and caption are the agent's own
/// statements, checked as any sender's are. The format is the caption's
/// grammar; the document meta rides the pointer as written.
pub struct HostFileInput {
    pub source: HostSource,
    pub name: String,
    pub media_type: String,
    pub caption: Option<String>,
    pub text_format: Option<crate::text::format::TextFormat>,
    pub document: Option<crate::content::DocumentMeta>,
    /// Who asked: its receipt is handed to this consumer alone
    /// ([`STDIO_CONSUMER`], or the HTTP token family).
    pub consumer: String,
    /// The message this one answers, in the same conversation.
    pub reply_to: Option<String>,
}
