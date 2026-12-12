//! A PDF's text, page by page, read from its content streams over the
//! bounded reader: the text-showing operators, form XObjects at most
//! [`MAX_FORM_DEPTH`] deep and each once per page, inline images skipped,
//! and the pages whose text is drawn invisibly (render mode 3, the OCR
//! layer of a scan) listed, since a person reading the page cannot see it
//! (docs/guidelines/agents.md A12; docs/guidelines/text.md T2, T6;
//! docs/guidelines/envelopes.md E10).
//!
//! Nothing runs and nothing is drawn: no OCR, no link is followed, no
//! annotation read. An encrypted file is refused, never decrypted. Every
//! call shares the reader's fuel, decoded-byte allowance and clock, here
//! [`TEXT_CLOCK`] for the whole document.

mod font_cache;
mod image;
mod image_header;
mod operand;
mod ops;

use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

use super::info::{self, PdfInfo};
use super::lexer::{MAX_ITEMS, Obj};
use super::reader::Doc;
use super::xref::soft;
use super::{Borrowed, Limits, MAX_DEPTH, MAX_PDF_PAGES, PdfError, RandomRead};
use font_cache::Fonts;
use ops::{Page, Resources, read_page, take};

/// A page runs at most this many operators; the rest of it is not read.
pub const MAX_PAGE_OPERATORS: u64 = 2_000_000;
/// A page yields at most this many bytes of text before cleaning.
pub const MAX_PAGE_TEXT: usize = 256 * 1024;
/// A document yields at most this many bytes of text before cleaning.
pub const MAX_DOCUMENT_TEXT: usize = 8 * 1024 * 1024;
/// Form XObjects nest at most this deep.
pub const MAX_FORM_DEPTH: usize = 8;
/// The whole document is read within this time.
pub const TEXT_CLOCK: Duration = Duration::from_secs(5);
const TEXT_FUEL: u64 = 512 * 1024 * 1024;
const TEXT_DECODED: usize = 256 * 1024 * 1024;

/// A PDF's text: each page's as drawn, before cleaning.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PdfText {
    /// Page by page, in reading order of the page tree.
    pub pages: Vec<String>,
    /// The pages, from 1, with text a person cannot see.
    pub invisible_pages: Vec<u32>,
    pub info: PdfInfo,
    /// The read is incomplete: a page or the document reached a cap, an
    /// operand was cut, a malformed token stopped a page, or a content or
    /// form stream could not be read. With no text, the read is no proof
    /// of a scan.
    pub truncated: bool,
}

pub(crate) fn text_limits() -> Limits {
    Limits {
        fuel: TEXT_FUEL,
        clock: TEXT_CLOCK,
        inflated: super::MAX_INFLATED,
        decoded: TEXT_DECODED,
    }
}

/// The text of a PDF. Run it off the async runtime: it reads for up to
/// [`TEXT_CLOCK`].
pub fn extract_text<R: RandomRead + ?Sized>(src: &R) -> Result<PdfText, PdfError> {
    extract_text_with(src, text_limits())
}

pub(crate) fn extract_text_with<R: RandomRead + ?Sized>(
    src: &R,
    limits: Limits,
) -> Result<PdfText, PdfError> {
    let src = Borrowed(src);
    let mut doc = Doc::new(&src, limits)?;
    let read = read(&mut doc);
    // Encryption seen anywhere, even by a read that then failed.
    if doc.protected() {
        return Err(PdfError::Encrypted);
    }
    read
}

fn read(doc: &mut Doc<'_>) -> Result<PdfText, PdfError> {
    doc.index()?;
    if doc.protected() {
        return Err(PdfError::Encrypted);
    }
    let text = doc.retrying(extract)?;
    doc.budget.check()?;
    Ok(text)
}

fn extract(doc: &mut Doc<'_>) -> Result<PdfText, PdfError> {
    let mut out = PdfText {
        info: soft(info::read(doc))?.unwrap_or_default(),
        ..PdfText::default()
    };
    let root = doc
        .trailer
        .get(b"Root")
        .cloned()
        .ok_or(PdfError::Malformed)?;
    let root = doc.dict(root)?;
    let tree = root.get(b"Pages").cloned().ok_or(PdfError::Malformed)?;
    let mut fonts = Fonts::default();
    let mut seen = HashSet::new();
    // A node's resources are read once and shared by everything below it.
    let mut stack = vec![(tree, 0usize, None::<Rc<Resources>>)];
    let mut total = 0usize;
    let mut damaged = false;
    while let Some((node, depth, inherited)) = stack.pop() {
        doc.budget.spend(8)?;
        if depth > MAX_DEPTH {
            return Err(PdfError::Malformed);
        }
        if let Obj::Ref(number, _) = node
            && !seen.insert(number)
        {
            return Err(PdfError::Malformed);
        }
        let mut dict = doc.dict(node)?;
        let resources = match take(&mut dict, b"Resources") {
            Some(own) => Some(Rc::new(Resources::read(doc, own)?)),
            None => inherited,
        };
        if dict.name(b"Type") == Some(b"Page") || dict.get(b"Kids").is_none() {
            if out.pages.len() as u32 >= MAX_PDF_PAGES {
                return Err(PdfError::TooLarge);
            }
            let mut page = Page::default();
            let resources = resources.unwrap_or_default();
            // The call's decoded bytes ran out: what was read stays, and
            // no later page could be read.
            let spent = match read_page(doc, &dict, resources, &mut page, &mut fonts) {
                Ok(()) => false,
                Err(PdfError::TooLarge) if total > 0 => true,
                Err(error) => return Err(error),
            };
            total += page.text.len();
            out.truncated |= page.full || page.clipped || page.damaged;
            damaged |= page.damaged;
            if page.invisible {
                out.invisible_pages.push(out.pages.len() as u32 + 1);
            }
            out.pages.push(page.text);
            if spent || total >= MAX_DOCUMENT_TEXT {
                out.truncated = true;
                break;
            }
            continue;
        }
        let kids = dict.get(b"Kids").cloned().ok_or(PdfError::Malformed)?;
        let Obj::Array(kids) = doc.resolve(kids)? else {
            return Err(PdfError::Malformed);
        };
        if stack.len() + kids.len() > 2 * MAX_ITEMS {
            return Err(PdfError::TooLarge);
        }
        doc.budget.spend(kids.len() as u64)?;
        stack.extend(
            kids.into_iter()
                .rev()
                .map(|kid| (kid, depth + 1, resources.clone())),
        );
    }
    // A damaged content stream that showed nothing is no scan: it is
    // malformed.
    if out.pages.is_empty() || (damaged && out.pages.iter().all(|page| page.trim().is_empty())) {
        return Err(PdfError::Malformed);
    }
    Ok(out)
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_bounds;
#[cfg(test)]
mod tests_limits;
#[cfg(test)]
mod tests_stops;
