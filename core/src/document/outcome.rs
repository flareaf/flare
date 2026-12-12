//! What the document commands answer, as closed unions the reader renders
//! (docs/guidelines/app.md F2, F3, F6; docs/guidelines/text.md T6;
//! docs/guidelines/envelopes.md E3, E10). No answer carries a key, a path,
//! a stamp or the markdown file; a page's text is shown as text.

use serde::Serialize;

use super::{Kind, Notice};
use crate::outcome::{DraftLink, Message, TextBlock, TextLink, TextMode};

/// The PDF annotation a checked link belongs to, as the renderer names it:
/// the webview binds a hotspot only to the annotation with this id (T6).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LinkArea {
    /// PDF.js's id for the annotation, held by reference: `12R`, `12R3`.
    pub id: String,
}

/// One heading of a document's contents.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutlineEntry {
    pub page: u32,
    /// The heading's place among its page's blocks.
    pub block: u32,
    pub level: u8,
    pub text: String,
}

/// One find hit: a UTF-16 range of its page's text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FindHit {
    pub page: u32,
    pub start: u32,
    pub end: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum DocumentOpen {
    Ok {
        kind: Kind,
        title: String,
        pages: u32,
        outline: Vec<OutlineEntry>,
        /// The file's size in bytes.
        bytes: u64,
        /// A DOCX's notices: tracked changes, comments, macros, omitted
        /// parts and truncation, each only when present (text.md T7).
        #[serde(skip_serializing_if = "Vec::is_empty")]
        notices: Vec<Notice>,
    },
    /// Not on this device yet: download it first.
    NotCached,
    /// Larger than a document may be read; it can still be saved.
    TooLarge,
    /// Not UTF-8, nothing left after cleaning, or a PDF that does not
    /// parse; it can still be saved.
    Unreadable,
    /// A PDF that is encrypted: never decrypted, never drawn; it can
    /// still be saved.
    Protected,
    /// A PDF that took longer to read than it may; it can still be saved.
    Timeout,
    /// Gone, expired, deleted or never here.
    NotFound,
    MediaOff,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum DocumentPage {
    Ok {
        text: String,
        /// Absent: the page is drawn literally (over T5's bounds).
        #[serde(skip_serializing_if = "TextMode::is_literal")]
        text_mode: TextMode,
        blocks: Vec<TextBlock>,
        links: Vec<TextLink>,
    },
    NotCached,
    TooLarge,
    Unreadable,
    /// No such page, or the document is gone.
    NotFound,
    MediaOff,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum DocumentFind {
    Ok {
        hits: Vec<FindHit>,
        /// More hits than the reader is given.
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        truncated: bool,
    },
    /// The query is empty or longer than 256 characters.
    Invalid,
    NotCached,
    TooLarge,
    Unreadable,
    NotFound,
    MediaOff,
    Failed,
}

/// What Copy all did; the clipboard is written in Rust, never the webview.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DocumentCopy {
    Copied,
    NotCached,
    TooLarge,
    Unreadable,
    NotFound,
    MediaOff,
    Failed,
}

/// The composer's preview of a long form: pure, nothing stored or sent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum LongFormView {
    Ok {
        /// The excerpt readers see first, a v1 caption.
        excerpt: String,
        #[serde(skip_serializing_if = "TextMode::is_literal")]
        text_mode: TextMode,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        blocks: Vec<TextBlock>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        links: Vec<DraftLink>,
        /// The whole cleaned source.
        bytes: u32,
        pages: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        name: String,
    },
    Empty,
    /// It fits one message: send it as text.
    NotLong,
    /// No opening fits the excerpt without cutting a word or code span.
    NoExcerpt,
    /// Over 1 MiB: attach it as a file.
    TooLong {
        bytes: u32,
    },
    /// The preview could not be made; the bridge's fallback, never an
    /// answer native gives and never a reason to send or refuse.
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
#[allow(
    clippy::large_enum_variant,
    reason = "Return one queued message without another allocation."
)]
pub enum SendLongForm {
    /// Queued and the draft's revision spent, now or by an earlier call of
    /// the same revision; the draft is cleared under `revision`.
    Queued {
        message: Message,
        revision: u64,
    },
    /// The asked revision is not the saved one; nothing was sent.
    Conflict {
        revision: u64,
    },
    /// That revision was sent before and its message is gone.
    Spent {
        revision: u64,
    },
    /// No opening fits the excerpt; the draft is kept.
    NoExcerpt,
    Empty,
    NotLong,
    TooLong {
        bytes: u32,
    },
    MediaOff,
    NotFound,
    Failed,
}

/// Why a document could not be read, shared by every reader command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    /// A PDF: its own commands answer (`pdf_open.rs`); markdown's cannot.
    Pdf,
    /// A DOCX: its own commands answer (`docx_open.rs`).
    Docx,
    NotCached,
    TooLarge,
    Unreadable,
    NotFound,
    MediaOff,
    Failed,
}

macro_rules! from_refused {
    ($($answer:ident),*) => {$(
        impl From<Refused> for $answer {
            fn from(refused: Refused) -> Self {
                match refused {
                    Refused::NotCached => Self::NotCached,
                    Refused::Pdf | Refused::Docx => Self::Unreadable,
                    Refused::TooLarge => Self::TooLarge,
                    Refused::Unreadable => Self::Unreadable,
                    Refused::NotFound => Self::NotFound,
                    Refused::MediaOff => Self::MediaOff,
                    Refused::Failed => Self::Failed,
                }
            }
        }
    )*};
}

from_refused!(DocumentOpen, DocumentPage, DocumentFind, DocumentCopy);
