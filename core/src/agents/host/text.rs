//! An attachment's text for its host, read once and handed out in windows:
//! the scope is checked before the transfer, after it and, through
//! [`Core::host_attachment_current`], before every later window, so a
//! retracted, expired or re-pointed file, a lost Read role or a
//! mentions-only room stops cached text from leaving (ARCHITECTURE.md §6;
//! docs/guidelines/agents.md A1, A4, A12; docs/guidelines/text.md T2, T3;
//! docs/guidelines/envelopes.md E10).
//!
//! The author, the file name, its description, the text and a PDF's
//! metadata are the member's own words: the CLI wraps each as untrusted.

use rusqlite::{OptionalExtension, params};
use unicode_segmentation::{GraphemeCursor, UnicodeSegmentation};
use zeroize::Zeroizing;

use super::extract;
use super::read::sender;
use super::{HostError, HostFile, HostKind, HostRead, HostSender, HostStamp};
use crate::document::LONG_FORM_MAX_BYTES;
use crate::document::long_form::verify_excerpt;
use crate::document::pdf::PdfInfo;
use crate::engine::{Core, Loaded};
use crate::store::attachments;
use crate::store::messages::bound_format;
use crate::text::clean_received_text;

/// Why a file has no text an agent can read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostUnreadable {
    Malformed,
    Encrypted,
    Timeout,
    NotUtf8,
    /// A PDF with no text drawn, such as a scan: there is no OCR.
    NoTextLayer,
    /// A PDF whose read stopped, at damage or a cap, before any text.
    Incomplete,
}

impl HostUnreadable {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Malformed => "malformed",
            Self::Encrypted => "encrypted",
            Self::Timeout => "timeout",
            Self::NotUtf8 => "not_utf8",
            Self::NoTextLayer => "no_text_layer",
            Self::Incomplete => "incomplete",
        }
    }
}

/// What reading an attachment as text came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostTextState {
    Text,
    /// An image, video, audio or other file: facts only.
    None,
    Unreadable(HostUnreadable),
    /// Over a reader's cap.
    TooLarge,
}

impl HostTextState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::None => "none",
            Self::Unreadable(_) => "unreadable",
            Self::TooLarge => "too_large",
        }
    }
}

/// An attachment's whole cleaned text, overwritten when dropped.
pub struct HostText {
    pub state: HostTextState,
    text: Zeroizing<String>,
    /// A cap cut the text short.
    pub truncated: bool,
    /// A PDF's pages from 1, each with the byte offset it starts at.
    pub page_starts: Vec<(u32, usize)>,
    /// A PDF's pages, from 1, whose text a person cannot see.
    pub invisible_pages: Vec<u32>,
    /// A PDF's own description of itself, each field cleaned (T1).
    pub metadata: Option<PdfInfo>,
}

/// One window of a text: its slice, where it starts and where the next
/// one does, if any.
pub struct HostWindow<'a> {
    pub text: &'a str,
    pub offset: usize,
    pub next_offset: Option<usize>,
}

/// Why no window can be given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostWindowError {
    /// The offset is no grapheme boundary of the text.
    Offset,
    /// The cluster at the offset alone is longer than the window: it is
    /// never split, and it takes a window of `needed` bytes.
    TooLarge { needed: usize },
}

impl HostText {
    pub(super) fn new(
        text: String,
        truncated: bool,
        page_starts: Vec<(u32, usize)>,
        invisible_pages: Vec<u32>,
        metadata: Option<PdfInfo>,
    ) -> Self {
        Self {
            state: HostTextState::Text,
            text: Zeroizing::new(text),
            truncated,
            page_starts,
            invisible_pages,
            metadata,
        }
    }

    pub(super) fn of_state(state: HostTextState) -> Self {
        Self {
            state,
            text: Zeroizing::new(String::new()),
            truncated: false,
            page_starts: Vec::new(),
            invisible_pages: Vec::new(),
            metadata: None,
        }
    }

    pub fn total_bytes(&self) -> usize {
        self.text.len()
    }

    /// At most `max` bytes of whole grapheme clusters from `offset`, never
    /// more and never a split cluster. The offset must be a grapheme
    /// boundary of the text; the caller decides which boundaries it issued.
    pub fn window(&self, offset: usize, max: usize) -> Result<HostWindow<'_>, HostWindowError> {
        let text = self.text.as_str();
        if offset > text.len() || !boundary(text, offset) {
            return Err(HostWindowError::Offset);
        }
        let rest = &text[offset..];
        let mut end = 0;
        for (at, cluster) in rest.grapheme_indices(true) {
            if at + cluster.len() > max {
                if at == 0 {
                    return Err(HostWindowError::TooLarge {
                        needed: cluster.len(),
                    });
                }
                break;
            }
            end = at + cluster.len();
        }
        let next = offset + end;
        Ok(HostWindow {
            text: &rest[..end],
            offset,
            next_offset: (next < text.len()).then_some(next),
        })
    }
}

fn boundary(text: &str, offset: usize) -> bool {
    text.is_char_boundary(offset)
        && GraphemeCursor::new(offset, text.len(), true)
            .is_boundary(text, 0)
            .unwrap_or(false)
}

/// What an agent reads of one attachment: its facts, who sent it, its text
/// and the identity a later window is checked against.
pub struct HostAttachmentText {
    pub file: HostFile,
    pub author: HostSender,
    pub text: HostText,
    pub stamp: HostStamp,
}

impl Core {
    /// Reads one attachment of a message the agent may read as text. Only a
    /// kind with text is transferred, as ciphertext, and decrypted chunk by
    /// chunk off the async runtime; the scope and the file are checked again
    /// before the text is returned. A long form whose caption does not open
    /// its source reads as an ordinary markdown file (E10).
    pub async fn host_attachment_text(
        &self,
        chat_id: &str,
        message_id: &str,
        index: u32,
    ) -> HostRead<HostAttachmentText> {
        let (mut file, stamp) = self
            .host_attachment_info(chat_id, message_id, index)
            .await?;
        let (author, caption) = self.host_author(chat_id, message_id, &mut file).await?;
        let text = match file.kind {
            HostKind::Image | HostKind::Video | HostKind::Audio | HostKind::File => {
                HostText::of_state(HostTextState::None)
            }
            kind @ (HostKind::LongForm
            | HostKind::Markdown
            | HostKind::Text
            | HostKind::Pdf
            | HostKind::Docx) => {
                let (_, sealed) = self
                    .host_attachment_sealed(chat_id, message_id, index)
                    .await?;
                if !stamp.names(&sealed) {
                    return Err(HostError::NoAttachment);
                }
                let text =
                    tokio::task::spawn_blocking(move || extract::extract(kind, &sealed.source()))
                        .await
                        .map_err(|_| HostError::Unavailable)??;
                if kind == HostKind::LongForm
                    && (text.state != HostTextState::Text || !verify_excerpt(&caption, &text.text))
                {
                    file.kind = HostKind::Markdown;
                }
                text
            }
        };
        self.host_attachment_current(chat_id, message_id, index, &stamp)
            .await?;
        Ok(HostAttachmentText {
            file,
            author,
            text,
            stamp,
        })
    }

    /// Who sent an attachment and what it is, checked as a read is, with no
    /// transfer and no extraction: the attribution a byte read or a save
    /// carries beside the file.
    pub async fn host_attachment_header(
        &self,
        chat_id: &str,
        message_id: &str,
        index: u32,
    ) -> HostRead<(HostFile, HostSender)> {
        let (mut file, _) = self
            .host_attachment_info(chat_id, message_id, index)
            .await?;
        let (author, _) = self.host_author(chat_id, message_id, &mut file).await?;
        Ok((file, author))
    }

    /// The message's author and caption. A long-form claim holds only on a
    /// message that is one, as `messages_read` shows it, and on a source no
    /// larger than a long form may be (T6).
    async fn host_author(
        &self,
        chat_id: &str,
        message_id: &str,
        file: &mut HostFile,
    ) -> HostRead<(HostSender, Zeroizing<String>)> {
        let (guard, loaded) = self.session().await;
        let (Loaded::Ready, Some(session)) = (loaded, guard.as_ref()) else {
            return Err(HostError::Unavailable);
        };
        let conn = session.store.conn();
        let row = conn
            .prepare_cached(concat!(
                "SELECT m.mine, m.sender, m.text, ",
                bound_format!(),
                " FROM messages m WHERE m.chat_id = ?1 AND m.id = ?2"
            ))
            .and_then(|mut statement| {
                statement
                    .query_row(params![chat_id, message_id], |row| {
                        Ok((
                            row.get::<_, bool>(0)?,
                            row.get::<_, Option<[u8; 32]>>(1)?,
                            Zeroizing::new(row.get::<_, String>(2)?),
                            row.get::<_, Option<u8>>(3)?,
                        ))
                    })
                    .optional()
            })
            .map_err(|_| HostError::Unavailable)?;
        let (mine, key, caption, format) = row.ok_or(HostError::NoSuchMessage)?;
        let key = if mine { Some(session.me()) } else { key };
        let author = key
            .map(|key| sender(conn, chat_id, &key))
            .transpose()?
            .flatten()
            .ok_or(HostError::NoSuchMessage)?;
        if file.kind == HostKind::LongForm {
            let files = attachments::files(conn, chat_id, message_id)
                .map_err(|_| HostError::Unavailable)?;
            let shown = clean_received_text(&caption);
            if files.len() != 1
                || format != Some(1)
                || shown.is_empty()
                || file.size > LONG_FORM_MAX_BYTES as u64
            {
                file.kind = HostKind::Markdown;
            }
        }
        Ok((author, caption))
    }
}
