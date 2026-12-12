//! Attachment display metadata and upload outcomes (docs/guidelines/app.md F2,
//! F3, F6; envelopes.md E3, E10; wireframes 9.2–9.3).

use serde::{Deserialize, Serialize};

use crate::outcome::Message;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaMeta {
    pub name: Option<String>,
    pub media_type: String,
    pub size: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration_ms: Option<u32>,
    pub waveform: Option<String>,
    pub thumbnail: Option<String>,
    /// An image's optional description (text.md T2); absent from older webviews.
    #[serde(default)]
    pub alt: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentState {
    Uploading,
    Sent,
    Remote,
    Downloading,
    Cached,
    Gone,
    Failed,
}

/// A message's attachment as the webview may see it: no storage address,
/// blob id, digest or key. Progress uses a separate, local transfer id.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentView {
    pub index: u32,
    pub media_type: String,
    pub name: Option<String>,
    pub size: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration_ms: Option<u32>,
    pub waveform: Option<String>,
    pub thumbnail: Option<String>,
    pub state: AttachmentState,
    pub transfer_id: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub manual_download: bool,
    /// The author's description of this image, omitted when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alt: Option<String>,
    /// A document this release reads, and whether it is a long form
    /// (E10); omitted for every other file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub document: Option<crate::document::DocumentView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum MediaBegin {
    Ok { transfer_id: String },
    TooLarge,
    MediaOff,
    NotFound,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PutChunk {
    Ok { received: u64 },
    Offset { expected: u64 },
    Unknown,
    Unreadable,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum MediaFinish {
    /// Sealed and ready to send. A PDF says what core read of it: its
    /// page count when counted, and whether it is encrypted (E10).
    Sealed {
        #[serde(skip_serializing_if = "Option::is_none")]
        pages: Option<u32>,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        protected: bool,
    },
    Short,
    Unknown,
    Unreadable,
    Failed,
}

/// Whether a PDF's cover was kept for its pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum MediaCover {
    Ok,
    /// Not a sealed, unprotected PDF awaiting send, or not a cover.
    Refused,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
#[allow(
    clippy::large_enum_variant,
    reason = "Return one queued message without another allocation."
)]
pub enum SendMedia {
    Queued { message: Message },
    TooLong,
    Unknown,
    MediaOff,
    NotFound,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CancelMedia {
    Cancelled,
    NotFound,
    Failed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Network {
    Wifi,
    Cellular,
    #[default]
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SetNetwork {
    Ok,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DownloadAttachment {
    Queued,
    Cached,
    Gone,
    NotFound,
    MediaOff,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SaveAttachment {
    Saved { name: String },
    NotFound,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ForwardMedia {
    Queued { count: u32 },
    NotAllowed { chat_id: String },
    Gone,
    NotFound,
    MediaOff,
    Failed,
}

/// What an explicit Play on a remote video gets (app.md F8). `Streaming`
/// names a short-lived local lease and the codecs native found in the
/// authenticated first group; the webview plays it only if the device
/// decodes them. Every other outcome plays the whole verified copy as
/// before, or says why it cannot; a build without verified-prefix
/// playback answers `Fallback`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum BeginVideoPlayback {
    Streaming { playback_id: String, codecs: String },
    Cached,
    Fallback,
    Gone,
    NotFound,
    MediaOff,
    Failed,
}

/// Ending a lease: `Gone` when it was already replaced or expired.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum EndVideoPlayback {
    Ended,
    Gone,
}

/// One local read of a live lease, for the shell's media scheme: the exact
/// verified bytes asked for, a refusal to wait longer, or nothing at all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlaybackRead {
    Bytes(Vec<u8>),
    Busy,
    Gone,
}
