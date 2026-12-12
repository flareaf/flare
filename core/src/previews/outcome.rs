//! The private preview commands' closed results, as the private bridge
//! renders them (docs/guidelines/app.md F3, F6; docs/guidelines/release.md
//! R9). No variant carries a remote reference, a key, raw network or
//! parser error text, or bytes for the webview to send back.

use serde::Serialize;

use crate::outcome::CommitDraft;

/// A link chosen for a preview, inspected without any network access.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum PreparePreview {
    /// One request may follow: `requestId` is opaque, single-use and lives
    /// for a minute; `origin` and `destination` are what it would contact.
    Ok {
        request_id: String,
        origin: String,
        destination: String,
    },
    /// This link is never fetched; it sends as text.
    Ineligible,
    /// The draft no longer has that link.
    Stale,
    /// This build or this cell offers no previews now.
    Unavailable,
    /// Not a person's open composer: an agent's session, a held room.
    NotAllowed,
    NotFound,
    Failed,
}

/// What became of one confirmed (or declined) request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum GeneratePreview {
    /// `handle` attaches this snapshot to the draft's send, once.
    Ready {
        handle: String,
        card: PreviewCard,
    },
    /// The person chose not to contact the site; nothing was requested.
    Declined,
    /// The site gave nothing usable, or could not or may not be reached:
    /// the link sends as text.
    NoPreview,
    /// The request was cancelled, replaced, expired or is not this
    /// account's; anything late is dropped.
    Expired,
    /// The cell stopped offering previews, or the chat stopped taking them.
    Unavailable,
    Failed,
}

/// A request or snapshot forgotten; it never fails.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CancelPreview {
    Ok,
}

/// The snapshot as the composer and the timeline draw it: the checked
/// link's own host, the cleaned words and a validated local JPEG as a
/// `data:` URL.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewCard {
    pub host: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
}

/// Sending the saved draft with its snapshot: a commit's own answer, or
/// that the snapshot cannot go and nothing was sent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
#[allow(
    clippy::large_enum_variant,
    reason = "The commit's own answer, passed through whole."
)]
pub enum PreviewCommit {
    Draft(CommitDraft),
    Preview(PreviewRefusal),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PreviewRefusal {
    /// The snapshot is gone, stale or no longer allowed; the draft is
    /// kept and may still go as text.
    PreviewUnavailable,
}

/// One message's accepted snapshot as this device draws it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageCard {
    pub message_id: String,
    #[serde(flatten)]
    pub display: WebDisplay,
}

/// Drawn, or withheld without its words or image: hidden for this one
/// message on this device, or every web preview turned off here. The
/// revision is the message's, for a later Show or Hide.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "display", rename_all = "snake_case")]
pub enum WebDisplay {
    Shown { card: PreviewCard, revision: u64 },
    Hidden { revision: u64 },
    Off,
}

/// The snapshots of the visible messages asked about; none while the cell
/// offers no previews.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PreviewCards {
    Ok { cards: Vec<MessageCard> },
    Failed,
}

/// Whether this device draws web previews for the signed-in person.
/// Changing it contacts no site and sends nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum WebPreviewDisplay {
    Ok {
        shown: bool,
    },
    /// The cell offers no previews now: there is nothing to draw.
    Unavailable,
    /// No person's session, or the store failed; nothing changed.
    Failed,
}
