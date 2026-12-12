//! A PDF's `/Info` strings: PDFDocEncoding, or UTF-16BE behind its byte
//! order mark, each cut as a label is cut (docs/guidelines/agents.md A12;
//! docs/guidelines/text.md T1, T2; docs/guidelines/envelopes.md E10).
//!
//! The six fields are the author's own words: core cleans them and the
//! host hands them to a harness only inside its untrusted wrapper.

use super::PdfError;
use super::lexer::{Dict, Obj};
use super::reader::Doc;
use crate::text::clean_label;

/// An `/Info` field keeps at most this many characters.
pub const INFO_CHARS: usize = 256;

/// The document information a PDF states about itself, cleaned (T1).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PdfInfo {
    pub title: Option<String>,
    pub author: Option<String>,
    pub subject: Option<String>,
    pub keywords: Option<String>,
    pub creator: Option<String>,
    pub producer: Option<String>,
}

impl PdfInfo {
    pub fn is_empty(&self) -> bool {
        [
            &self.title,
            &self.author,
            &self.subject,
            &self.keywords,
            &self.creator,
            &self.producer,
        ]
        .iter()
        .all(|field| field.is_none())
    }
}

/// The trailer's `/Info`, if it names a dictionary; a field that is no
/// string, or cleans to nothing, is none.
pub(super) fn read(doc: &mut Doc<'_>) -> Result<PdfInfo, PdfError> {
    let Some(info) = doc.trailer.get(b"Info").cloned() else {
        return Ok(PdfInfo::default());
    };
    let Obj::Dict(info) = doc.resolve(info)? else {
        return Ok(PdfInfo::default());
    };
    let mut get = |key: &[u8]| field(doc, &info, key);
    Ok(PdfInfo {
        title: get(b"Title")?,
        author: get(b"Author")?,
        subject: get(b"Subject")?,
        keywords: get(b"Keywords")?,
        creator: get(b"Creator")?,
        producer: get(b"Producer")?,
    })
}

fn field(doc: &mut Doc<'_>, info: &Dict, key: &[u8]) -> Result<Option<String>, PdfError> {
    let Some(value) = info.get(key).cloned() else {
        return Ok(None);
    };
    Ok(match doc.resolve(value)? {
        Obj::Str(bytes) => clean_label(&text_string(&bytes), INFO_CHARS),
        _ => None,
    })
}

/// A PDF text string: UTF-16BE after `FE FF`, else PDFDocEncoding.
pub(super) fn text_string(bytes: &[u8]) -> String {
    match bytes.strip_prefix(&[0xfe, 0xff]) {
        Some(wide) => {
            let units = wide
                .chunks_exact(2)
                .map(|pair| u16::from_be_bytes([pair[0], pair[1]]));
            char::decode_utf16(units)
                .map(|unit| unit.unwrap_or(char::REPLACEMENT_CHARACTER))
                .collect()
        }
        None => bytes.iter().map(|&byte| pdf_doc(byte)).collect(),
    }
}

/// PDFDocEncoding: Latin-1 but for its own 0x18–0x1F and 0x80–0xA0.
pub(super) fn pdf_doc(byte: u8) -> char {
    const LOW: [char; 8] = ['˘', 'ˇ', 'ˆ', '˙', '˝', '˛', '˚', '˜'];
    const HIGH: [char; 33] = [
        '•', '†', '‡', '…', '—', '–', 'ƒ', '⁄', '‹', '›', '−', '‰', '„', '“', '”', '‘', '’', '‚',
        '™', 'ﬁ', 'ﬂ', 'Ł', 'Œ', 'Š', 'Ÿ', 'Ž', 'ı', 'ł', 'œ', 'š', 'ž', '\u{FFFD}', '€',
    ];
    match byte {
        0x18..=0x1f => LOW[usize::from(byte - 0x18)],
        0x80..=0xa0 => HIGH[usize::from(byte - 0x80)],
        _ => char::from(byte),
    }
}
