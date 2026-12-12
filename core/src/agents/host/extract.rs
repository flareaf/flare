//! An attachment's text for its host, by kind: a long form's or a markdown
//! file's source as written, a text file's strict UTF-8, a PDF's text page
//! by page, a DOCX's pages as the reader parsed them; facts only for
//! images, video, audio and other files, and no decoder for them
//! (docs/guidelines/agents.md A1, A4, A12; docs/guidelines/text.md T2, T3,
//! T7; docs/guidelines/envelopes.md E10).
//!
//! Markdown is never parsed for an agent, so a hostile one is only bounded
//! bytes here. Everything is cleaned as prose is (T2) but not cut at a
//! message's limit; at most [`MAX_EXTRACT_BYTES`] leave, cut on a grapheme.
//! Nothing runs, nothing is converted elsewhere, and there is no OCR.

use unicode_segmentation::UnicodeSegmentation;
use zeroize::Zeroizing;

use super::text::{HostText, HostTextState, HostUnreadable};
use super::{HostError, HostKind, HostRead};
use crate::document::Notice;
use crate::document::docx::{self, DocxError};
use crate::document::pdf::{self, PdfError, RandomRead};
use crate::media::MediaSource;
use crate::text::clean_text;

/// At most this many bytes of cleaned text are kept for one attachment.
pub const MAX_EXTRACT_BYTES: usize = 4 * 1024 * 1024;
/// A text file is read this far at most: cleaning may remove characters,
/// so more than the cap is read, and a longer file is cut.
const MAX_READ_BYTES: u64 = 2 * MAX_EXTRACT_BYTES as u64;
/// A file is read this many bytes at a time.
const READ_STEP: u64 = 4 * 1024 * 1024;
const BOM: &[u8] = b"\xef\xbb\xbf";
/// Pages come apart by a blank line.
const PAGE_BREAK: &str = "\n\n";

/// The text `source` holds as `kind`; run it off the async runtime.
pub(super) fn extract(kind: HostKind, source: &MediaSource) -> HostRead<HostText> {
    Ok(match kind {
        HostKind::LongForm | HostKind::Markdown | HostKind::Text => {
            let (bytes, whole) = prefix(source)?;
            text_of(&bytes, whole)
        }
        HostKind::Pdf => pdf_of(source),
        HostKind::Docx => docx_of(source),
        HostKind::Image | HostKind::Video | HostKind::Audio | HostKind::File => {
            HostText::of_state(HostTextState::None)
        }
    })
}

/// The first [`MAX_READ_BYTES`] of the file, and whether that is all of it.
fn prefix(source: &MediaSource) -> HostRead<(Zeroizing<Vec<u8>>, bool)> {
    let end = source.plain_len.min(MAX_READ_BYTES);
    let mut bytes = Zeroizing::new(Vec::with_capacity(end as usize));
    let mut at = 0;
    while at < end {
        let last = (at + READ_STEP).min(end) - 1;
        let part = Zeroizing::new(
            source
                .read_range(at, last)
                .map_err(|_| HostError::Unavailable)?,
        );
        bytes.extend_from_slice(&part);
        at = last + 1;
    }
    Ok((bytes, end == source.plain_len))
}

/// Strict UTF-8 without its byte order mark, cleaned (T2) and capped. When
/// EOF is unknown the last cluster may continue beyond the raw prefix: it
/// goes unless the output cap already ended earlier.
pub(super) fn text_of(bytes: &[u8], whole: bool) -> HostText {
    let bytes = bytes.strip_prefix(BOM).unwrap_or(bytes);
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) if !whole && error.error_len().is_none() => {
            match std::str::from_utf8(&bytes[..error.valid_up_to()]) {
                Ok(text) => text,
                Err(_) => return unreadable(HostUnreadable::NotUtf8),
            }
        }
        Err(_) => return unreadable(HostUnreadable::NotUtf8),
    };
    let (mut text, cut) = capped(clean_text(text));
    if !whole && !cut {
        let end = text
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(at, _)| at);
        text.truncate(end);
    }
    HostText::new(text, cut || !whole, Vec::new(), Vec::new(), None)
}

/// A PDF's pages, each cleaned (T2), apart by a blank line, with where
/// each page starts. A file with no text at all has no text layer.
fn pdf_of<R: RandomRead + ?Sized>(source: &R) -> HostText {
    let read = match pdf::extract_text(source) {
        Ok(read) => read,
        Err(PdfError::Malformed) => return unreadable(HostUnreadable::Malformed),
        Err(PdfError::Encrypted) => return unreadable(HostUnreadable::Encrypted),
        Err(PdfError::Timeout) => return unreadable(HostUnreadable::Timeout),
        Err(PdfError::TooLarge) => return HostText::of_state(HostTextState::TooLarge),
    };
    pdf_text(read)
}

/// Projection preserves incomplete reads even when cleaning leaves no text.
fn pdf_text(read: pdf::PdfText) -> HostText {
    let mut text = String::new();
    let mut starts = Vec::with_capacity(read.pages.len());
    for (index, page) in read.pages.iter().enumerate() {
        let page = Zeroizing::new(clean_text(page));
        if !page.is_empty() && !text.is_empty() {
            text.push_str(PAGE_BREAK);
        }
        starts.push((index as u32 + 1, text.len()));
        text.push_str(&page);
    }
    let info = Some(read.info);
    if text.is_empty() {
        // A read that stopped early (damage, a cap, an image whose end is
        // unknown) says so; only a completed read with no text is a scan.
        let reason = if read.truncated {
            HostUnreadable::Incomplete
        } else {
            HostUnreadable::NoTextLayer
        };
        let mut none = unreadable(reason);
        none.metadata = info;
        none.truncated = read.truncated;
        return none;
    }
    let (text, cut) = capped(text);
    starts.retain(|(_, at)| *at <= text.len());
    HostText::new(
        text,
        cut || read.truncated,
        starts,
        read.invisible_pages,
        info,
    )
}

/// A DOCX's pages as plain text (`docx::plain`), with where each page
/// starts; a document the reader leaves pages out of is truncated here too.
fn docx_of<R: RandomRead + ?Sized>(source: &R) -> HostText {
    let read = match docx::open(source) {
        Ok(read) => read,
        Err(DocxError::Malformed) => return unreadable(HostUnreadable::Malformed),
        Err(DocxError::Encrypted) => return unreadable(HostUnreadable::Encrypted),
        Err(DocxError::Timeout) => return unreadable(HostUnreadable::Timeout),
        Err(DocxError::TooLarge) => return HostText::of_state(HostTextState::TooLarge),
    };
    let truncated = read.notices.contains(&Notice::Truncated);
    let (text, mut starts) = docx::plain(&read);
    let (text, cut) = capped(text);
    starts.retain(|(_, at)| *at <= text.len());
    HostText::new(text, cut || truncated, starts, Vec::new(), None)
}

fn unreadable(reason: HostUnreadable) -> HostText {
    HostText::of_state(HostTextState::Unreadable(reason))
}

/// At most [`MAX_EXTRACT_BYTES`], ending on a grapheme boundary; whether
/// anything was cut.
pub(super) fn capped(mut text: String) -> (String, bool) {
    if text.len() <= MAX_EXTRACT_BYTES {
        return (text, false);
    }
    let mut end = 0;
    for (at, cluster) in text.grapheme_indices(true) {
        if at + cluster.len() > MAX_EXTRACT_BYTES {
            break;
        }
        end = at + cluster.len();
    }
    text.truncate(end);
    (text, true)
}

#[cfg(test)]
mod tests;
