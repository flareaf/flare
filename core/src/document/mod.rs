//! Documents in a chat: a long form sent as a v1 excerpt over one encrypted
//! `text/markdown` attachment, a PDF counted and checked natively before
//! the webview draws it, a DOCX parsed natively into pages, and the paged
//! reader every document opens into (docs/guidelines/envelopes.md E10;
//! docs/guidelines/text.md T2, T5–T7; docs/guidelines/delivery.md D11–D13;
//! docs/guidelines/app.md F2, F6).
//!
//! The media type of the pointer is the one source of truth for what a
//! document is: there is no kind on the wire. Document text is indexed
//! nowhere and cached nowhere: each read decrypts the verified cache again,
//! so expiry, erasure or a replaced copy voids the next call.

use serde::Serialize;

#[cfg(test)]
mod cut_tests;
pub mod docx;
mod docx_open;
mod find;
mod fold;
pub(crate) mod long_form;
mod outcome;
pub(crate) mod pages;
pub mod pdf;
mod pdf_open;
mod read;
mod send;
#[cfg(test)]
mod tests;

pub use docx::Notice;
pub use outcome::{
    DocumentCopy, DocumentFind, DocumentOpen, DocumentPage, FindHit, LinkArea, LongFormView,
    OutlineEntry, SendLongForm,
};
pub(crate) use read::verify_cached;
pub use send::long_form_view;

/// A long form's whole source is at most this many bytes of cleaned UTF-8,
/// and no document larger than this is read (T6).
pub const LONG_FORM_MAX_BYTES: usize = 1_048_576;
/// A long form's excerpt is at most this many bytes (T6).
pub const EXCERPT_MAX_BYTES: usize = 2048;
/// A long form's excerpt is at most this many lines, the timeline's fold.
pub const EXCERPT_MAX_LINES: usize = 24;
/// A page is at most this many bytes, so it is bounded as a message is.
pub const PAGE_MAX_BYTES: usize = crate::text::MAX_TEXT_BYTES;
/// A document has at most this many pages; the page cut keeps it so.
pub const MAX_PAGES: usize = 256;
/// The contents list at most this many headings.
pub const MAX_OUTLINE: usize = 512;
/// A heading in the contents is at most this many characters (T1's rule).
pub const OUTLINE_LABEL_CHARS: usize = 128;
/// Find returns at most this many hits.
pub const MAX_HITS: usize = 1000;
/// A find query is 1 to this many characters.
pub const MAX_QUERY_CHARS: usize = 256;

/// The media type a long form's attachment carries.
pub const MARKDOWN: &str = "text/markdown";

/// What a document is, by its pointer's media type alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Markdown,
    Pdf,
    Docx,
}

impl Kind {
    pub fn of(media_type: &str) -> Option<Kind> {
        let media_type = media_type.to_ascii_lowercase();
        match media_type.as_str() {
            MARKDOWN => Some(Kind::Markdown),
            "application/pdf" => Some(Kind::Pdf),
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
            | "application/vnd.openxmlformats-officedocument.wordprocessingml.template"
            | "application/vnd.ms-word.document.macroenabled.12" => Some(Kind::Docx),
            _ => None,
        }
    }
}

/// A document attachment as the webview sees it (`AttachmentView.document`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DocumentView {
    pub kind: Kind,
    /// Claimed or verified long form; a differing excerpt is none.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub long_form: bool,
    /// A PDF's page count, from its pointer or its sender's core.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pages: Option<u32>,
    /// A PDF's first page, a base64url JPEG drawn before download.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cover: Option<String>,
}

/// The view of a stored attachment: its kind, its long form state (1
/// claimed, 2 verified; 0 differs) and a PDF's page count and cover.
pub(crate) fn view(
    media_type: &str,
    long_form: Option<u8>,
    pages: Option<u32>,
    cover: Option<String>,
) -> Option<DocumentView> {
    Kind::of(media_type).map(|kind| {
        let pdf = kind == Kind::Pdf;
        DocumentView {
            kind,
            long_form: matches!(long_form, Some(1 | 2)),
            pages: pages.filter(|_| pdf),
            cover: cover.filter(|_| pdf),
        }
    })
}
