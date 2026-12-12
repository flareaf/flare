//! Message content (ARCHITECTURE.md §1, D10, §6, §8; docs/guidelines/envelopes.md E1, E4):
//! what travels inside the end-to-end encryption. Schemas only: the
//! server never sees any of it, so there are no paths. The `core/` crate
//! owns the wire types; they are documented here for review in one place.
//! Adding a kind is its type (in the file of who sends it), its variant
//! in `Content` and its entry in `schemas(...)`.

use serde::Serialize;
use utoipa::{OpenApi, ToSchema};

mod account;
mod agents;
mod group;

pub use account::{
    AccountNotice, ContactHandleFrame, ContactHandleProof, ContactHandleStatus, DeleteForMe,
    HandleActFrame, HandleActKind, History, HistoryBlob, HistoryReceipt, Sync, SyncBlock,
    SyncContact, SyncRead, SyncSetting,
};
pub use agents::{
    AgentCard, AgentConsent, AgentOffer, AgentRenewal, AgentSetting, AgentStatus, AiLine,
    AppSignOut, AppStatus, Ask, AskAnswer, HeldSend, Role, SendVerdict,
};
pub use group::{GroupState, TreeBlob};

const DESCRIPTION: &str = "\
What clients put inside the end-to-end encryption. The delivery service
carries it as `message/mls` ciphertext and never sees these shapes, so this
document has schemas and no paths.

Who sent a message, and whether a person or an agent wrote it, is not in
the content: it comes from the sender's MLS credential, which the sender's
account signed. An agent cannot claim to be a person by typing it.

Application message kinds and the JSON carried in MLS extensions are
documented here. The extension schemas are not application message kinds.

## Server cost of a new kind

Adding a kind changes clients only, because the server never reads
content. Forward, mentions, polls and each person's consent to an agent
are therefore product decisions that need no server work.
";

#[derive(OpenApi)]
#[openapi(
    info(title = "Flare message content", version = "0.1.0", description = DESCRIPTION),
    components(schemas(
        Content, Text, Reaction, Media, Attachment, Ask, AskAnswer, HeldSend, SendVerdict,
        AgentSetting, AgentConsent, AgentOffer, Receipt, Timer, Profile, CallSignal, AccountNotice,
        DeleteForMe, AgentStatus, ContactCard, Reach, DeliveryRef, Edit, Retract, Sync, SyncBlock,
        SyncRead, SyncContact, SyncSetting, History, HistoryBlob, AppStatus, AppSignOut, AgentRenewal,
        HistoryReceipt, Pin,
        HandleActFrame, HandleActKind, ContactHandleFrame, ContactHandleProof, ContactHandleStatus,
        AgentCard,
        AiLine, Role, GroupState, TreeBlob
    ))
)]
pub struct Doc;

/// One application message. `kind` says which.
#[derive(Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Content {
    Text(Text),
    Reaction(Reaction),
    Media(Media),
    Ask(Ask),
    AskAnswer(AskAnswer),
    HeldSend(HeldSend),
    SendVerdict(SendVerdict),
    AgentSetting(AgentSetting),
    AgentConsent(AgentConsent),
    AgentOffer(AgentOffer),
    Receipt(Receipt),
    Timer(Timer),
    Profile(Profile),
    CallSignal(CallSignal),
    AccountNotice(AccountNotice),
    DeleteForMe(DeleteForMe),
    AgentStatus(AgentStatus),
    ContactCard(ContactCard),
    Reach(Reach),
    DeliveryRef(DeliveryRef),
    Edit(Edit),
    Retract(Retract),
    Pin(Pin),
    Sync(Sync),
    History(History),
    HistoryReceipt(HistoryReceipt),
    AppSignOut(AppSignOut),
    AgentRenewal(AgentRenewal),
}

/// A text message. Decided (D10).
#[derive(Serialize, ToSchema)]
pub struct Text {
    /// The text as typed. Receivers clean and limit it before display
    /// (T-rules); software text is drawn with headings, lists and code,
    /// and nothing in it is run (wireframe 10.6).
    pub body: String,
    /// The message this replies to. Decided (D10).
    pub reply_to: Option<String>,
    /// Identity keys (base64url) of the members named with `@`; for an
    /// agent, use its agent key (roadmap decision 43).
    pub mentions: Vec<String>,
    /// True when this text was forwarded from another conversation: the
    /// receiver sees "Forwarded" and not where from (wireframe 9.5).
    /// Proposed (open question 14).
    pub forwarded: bool,
}

/// A reaction. Decided (D10).
#[derive(Serialize, ToSchema)]
pub struct Reaction {
    pub target: String,
    pub emoji: String,
    /// True takes the reaction back.
    pub remove: bool,
}

/// Photos, videos, files or a voice note, as one message. Decided (D10).
#[derive(Serialize, ToSchema)]
pub struct Media {
    /// Several photos travel together (wireframe 9.3).
    pub attachments: Vec<Attachment>,
    pub caption: Option<String>,
    pub reply_to: Option<String>,
    /// True when these files were forwarded from another conversation.
    /// Proposed (open question 14).
    pub forwarded: bool,
    /// Identity keys (base64url) of the members named in a long form's
    /// excerpt, as a text's `mentions`; omitted when empty. Decided (task
    /// 25, envelopes.md E10); no cell handler reads it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<String>,
}

/// A pointer to one encrypted blob on the server, with the key to open
/// it. The key exists only here, inside the encryption.
#[derive(Serialize, ToSchema)]
pub struct Attachment {
    /// Where to download it: `GET /v1/blobs/{blob_id}`.
    pub blob_id: String,
    /// Base64url. The key the blob was encrypted with, made for this one
    /// file.
    pub key: String,
    /// Base64url SHA-256 of the encrypted blob, checked after download.
    pub digest: String,
    /// Bytes, before encryption.
    pub size: u64,
    pub media_type: String,
    /// The file name. Untrusted text to every receiver (§6).
    pub name: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// For audio and video. A voice note is audio with a `waveform`.
    pub duration_ms: Option<u32>,
    /// Base64url. Loudness samples, so a voice note draws before it
    /// downloads.
    pub waveform: Option<String>,
    /// Base64url. A tiny blurred preview, so a photo has a shape before
    /// "Tap to download" (wireframe 9.3). Location and camera data were
    /// removed before any of this was made (9.2).
    pub thumbnail: Option<String>,
    /// A photo's or GIF's description, by its author, for people who
    /// can't see it: plain text (T2), at most 1,024 bytes, omitted when
    /// absent. Older readers ignore it; a receiver drops one it can't use
    /// and keeps the picture. Decided (task 19); no cell handler reads it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alt: Option<String>,
    /// What a document is to its readers, read tolerantly: anything
    /// malformed is no meta and never costs the message. Omitted for every
    /// other file. Decided (task 25, envelopes.md E10); no cell handler
    /// reads it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub document: Option<DocumentMeta>,
    /// A `video/mp4`'s commitments to each group of 16 sealed records,
    /// base64url without padding, from a client built with the rehearsal
    /// `progressive-video` feature only; omitted otherwise. The client
    /// decrypts and checks it (envelopes.md E12); it is no cell transport
    /// parameter, and no cell handler reads, stores or forwards it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progressive_v1: Option<String>,
}

/// A document pointer's meta. With one `text/markdown` attachment and a
/// `text_format: 1` caption, `long_form: true` says the caption is the
/// opening of the file: readers draw the excerpt and open the rest as
/// pages (text.md T6). The media type alone says what kind of document it
/// is. Decided (task 25). On an `application/pdf` attachment, `pages` and
/// `cover` describe it before it is downloaded (task 26).
#[derive(Serialize, ToSchema)]
pub struct DocumentMeta {
    /// Omitted when false.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub long_form: bool,
    /// A PDF's page count, 1 to 2,000, as its sender's core counted the
    /// leaves of its page tree. Omitted when unknown; a value out of range
    /// drops only itself, one of another type drops the whole meta.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(minimum = 1, maximum = 2000)]
    pub pages: Option<u32>,
    /// A PDF's first page as a JPEG in unpadded base64url, at most 12,288
    /// characters, drawn by a person's own app from the file they chose.
    /// Omitted when absent; one too long or not base64url drops only itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(max_length = 12288)]
    pub cover: Option<String>,
}

/// "Read up to here". Proposed (open question 13).
#[derive(Serialize, ToSchema)]
pub struct Receipt {
    pub read_through: String,
}

/// Sets or clears the conversation's disappearing timer. Decided (D10).
/// Every device deletes on its own clock; an agent may keep what it read
/// (§8), which is why wireframe 2.9 says so before the timer is set.
#[derive(Serialize, ToSchema)]
pub struct Timer {
    /// Seconds a message lives after it is sent. Absent turns it off.
    pub seconds: Option<u32>,
}

/// A member's name and photo. Decided (§7): they travel inside groups and
/// never reach the server.
#[derive(Serialize, ToSchema)]
pub struct Profile {
    pub name: String,
    /// The envelope id and date identify the original name edit.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub versioned: bool,
    pub photo: Option<Attachment>,
}

/// Private 1:1 MLS signaling for end-to-end encrypted WebRTC (ring 7).
#[derive(Serialize, ToSchema)]
pub struct CallSignal {
    pub call_id: String,
    /// The signed negotiation id; on the initial offer it equals `call_id`.
    pub offer_id: String,
    /// The exact destination device's base64url signing key, when addressing
    /// one leaf. Absent on the initial offer.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub target: Option<String>,
    /// `offer`, `answer`, `candidate` or `hangup`.
    pub step: String,
    /// An SDP with a DTLS fingerprint, ICE candidate, or closed hangup reason.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub payload: Option<String>,
}

/// My own contact card only: a fresh `once` contact token of mine
/// (roadmap decision 9).
#[derive(Serialize, ToSchema)]
pub struct ContactCard {
    /// Untrusted text.
    pub name: String,
    /// The token the receiver can spend to reach the sender.
    pub contact_token: Option<String>,
}

/// A contact token of the sender, minted for the one person this
/// one-to-one is with: `many` uses, no expiry, deleted when they are
/// blocked or removed. A group add claims the sender's key packages
/// with it. Decided (roadmap decision 25).
#[derive(Serialize, ToSchema)]
pub struct Reach {
    pub contact_token: String,
    /// Shared-grant generation: an integer, never null. Absent in the
    /// original single-device format, which means generation zero.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub generation: Option<u64>,
}

/// A device reports its own opaque delivery reference to the authenticated
/// peer of a pre-F1 1:1. Both reports are needed to upgrade its MLS context.
#[derive(Serialize, ToSchema)]
pub struct DeliveryRef {
    pub member_ref: String,
    /// A digest of both authenticated reference offers, when known.
    pub pair: Option<String>,
}

/// Changes my own message's text, within 24 hours of sending; receivers
/// refuse a later one and keep the newest edit. Decided (roadmap decision 2).
#[derive(Serialize, ToSchema)]
pub struct Edit {
    pub target: String,
    pub body: String,
}

/// Deletes my own messages for everyone, within 24 hours of sending.
/// Decided (roadmap decision 2).
#[derive(Serialize, ToSchema)]
pub struct Retract {
    pub targets: Vec<String>,
}

/// Pins or unpins one message for everyone in this conversation: only its
/// id and the state wanted, never its text, file or a quote of it. Sent by
/// a person's device that may post here; `sent_at` orders it and every
/// device keeps it as sent, refusing one more than five minutes ahead of its
/// own clock as corrected by the cell's. Receivers refuse it from an agent
/// or a member who may not post, keep the newest by `(sent_at, sender, id)`
/// with an unpin kept as a tombstone, and drop it for a message they do not
/// have. A saved message never travels: it is local. Older clients ignore
/// the kind. Decided (chat UX 15).
#[derive(Serialize, ToSchema)]
pub struct Pin {
    pub target: String,
    pub pinned: bool,
}
