//! What a PDF font's codes mean as text: a `/ToUnicode` CMap first, then a
//! simple font's encoding with its `/Differences` through a subset of the
//! Adobe Glyph List; a composite font without a map yields U+FFFD per code
//! (docs/guidelines/agents.md A12; docs/guidelines/text.md T2;
//! docs/guidelines/envelopes.md E10).
//!
//! Every part is bounded: a map as `cmap` bounds it, each code decoded
//! spends the fuel its lookup may take, and decoding stops past the
//! caller's limit.
//! Nothing here is drawn; glyph shapes are never read.

mod cmap;

use super::PdfError;
use super::glyphs::{base, glyph};
use super::lexer::{Budget, Dict, Obj};
use super::reader::{Doc, Entry, header};
use super::xref::soft;
use cmap::{CMap, cmap};

/// A font as text: its code width, its map and its simple encoding.
pub(super) struct Font {
    /// A composite font reads two-byte codes unless its map says otherwise.
    composite: bool,
    map: Option<CMap>,
    /// A simple font's 256 codes; none for a composite font.
    simple: Option<Vec<Option<char>>>,
}

impl Font {
    /// The font used when a page names none, or one that cannot be read.
    pub(super) fn standard() -> Self {
        Self {
            composite: false,
            map: None,
            simple: Some(base(b"StandardEncoding")),
        }
    }

    /// Appends the text `bytes` show, stopping once `out` holds more than
    /// `limit` bytes.
    pub(super) fn decode(
        &self,
        budget: &Budget,
        bytes: &[u8],
        out: &mut String,
        limit: usize,
    ) -> Result<(), PdfError> {
        let cost = self.map.as_ref().map_or(1, CMap::cost);
        let mut at = 0;
        while at < bytes.len() && out.len() <= limit {
            budget.spend(cost)?;
            let rest = &bytes[at..];
            let len = self.code_len(rest);
            let code = rest[..len]
                .iter()
                .fold(0u32, |code, byte| code << 8 | u32::from(*byte));
            at += len;
            if let Some(text) = self.map.as_ref().and_then(|map| map.get(code, len)) {
                out.push_str(&text);
                continue;
            }
            match &self.simple {
                Some(table) => {
                    if let Some(c) = table.get(code as usize).copied().flatten() {
                        out.push(c);
                    }
                }
                None => out.push(char::REPLACEMENT_CHARACTER),
            }
        }
        Ok(())
    }

    fn code_len(&self, rest: &[u8]) -> usize {
        let len = self
            .map
            .as_ref()
            .and_then(|map| map.code_len(rest))
            .unwrap_or(if self.composite { 2 } else { 1 });
        len.clamp(1, rest.len())
    }
}

/// The font a resource names; one that cannot be read reads as standard.
pub(super) fn load(doc: &mut Doc<'_>, font: Obj) -> Result<Font, PdfError> {
    let Some(Obj::Dict(dict)) = soft(doc.resolve(font))? else {
        return Ok(Font::standard());
    };
    let map = match dict.get(b"ToUnicode").cloned() {
        Some(map) => match soft(stream(doc, &map))?.flatten() {
            Some((_, data)) => soft(cmap(&doc.budget, &data))?,
            None => None,
        },
        None => None,
    };
    if dict.name(b"Subtype") == Some(b"Type0") {
        return Ok(Font {
            composite: true,
            map,
            simple: None,
        });
    }
    let simple = match dict.get(b"Encoding").cloned() {
        Some(encoding) => match soft(doc.resolve(encoding))? {
            Some(Obj::Name(name)) => base(&name),
            Some(Obj::Dict(encoding)) => {
                let name = encoding
                    .name(b"BaseEncoding")
                    .unwrap_or(b"StandardEncoding");
                let mut table = base(name);
                differences(doc, &encoding, &mut table)?;
                table
            }
            _ => base(b"StandardEncoding"),
        },
        None => base(b"StandardEncoding"),
    };
    Ok(Font {
        composite: false,
        map,
        simple: Some(simple),
    })
}

/// The stream an object names, decoded: none when it names no stream.
pub(super) fn stream(doc: &mut Doc<'_>, value: &Obj) -> Result<Option<(Dict, Vec<u8>)>, PdfError> {
    let Obj::Ref(number, _) = *value else {
        return Ok(None);
    };
    match doc.entries.get(&number).copied() {
        Some(Entry::At { offset, .. }) => doc.stream(offset, Some(number)).map(Some),
        _ => Ok(None),
    }
}

/// A stream's dictionary alone, read before any of its data is decoded.
pub(super) fn stream_dict(doc: &mut Doc<'_>, value: &Obj) -> Result<Option<Dict>, PdfError> {
    let Obj::Ref(number, _) = *value else {
        return Ok(None);
    };
    let Some(Entry::At { offset, .. }) = doc.entries.get(&number).copied() else {
        return Ok(None);
    };
    let mut lexer = doc.lexer(offset);
    header(&mut lexer, Some(number))?;
    Ok(match lexer.object(0)? {
        Obj::Dict(dict) => Some(dict),
        _ => None,
    })
}

fn differences(
    doc: &mut Doc<'_>,
    encoding: &Dict,
    table: &mut [Option<char>],
) -> Result<(), PdfError> {
    let Some(list) = encoding.get(b"Differences").cloned() else {
        return Ok(());
    };
    let Some(Obj::Array(items)) = soft(doc.resolve(list))? else {
        return Ok(());
    };
    let mut code: Option<usize> = None;
    for item in items {
        doc.budget.spend(1)?;
        match item {
            Obj::Int(at) => code = usize::try_from(at).ok(),
            Obj::Name(name) => {
                if let Some(at) = code.filter(|at| *at < table.len()) {
                    // A ligature's name reads as its first character here:
                    // a simple font's code is one character.
                    table[at] = glyph(&name).and_then(|text| text.chars().next());
                    code = Some(at + 1);
                }
            }
            _ => {}
        }
    }
    Ok(())
}
