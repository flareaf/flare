//! A PDF's cross-reference as the file states it: classic tables,
//! cross-reference streams and hybrid files, newest section first along a
//! `/Prev` chain that may not repeat (docs/guidelines/envelopes.md E10;
//! text.md T6). The scan that rebuilds a broken one is in `recover.rs`.
//!
//! Every trailer and cross-reference stream dictionary is checked for
//! `/Encrypt` as soon as it parses, before any row is decoded and whichever
//! one ends up chosen: PDF.js may choose another.

use std::collections::HashSet;

use super::lexer::{Dict, Obj, Token};
use super::reader::{Doc, Entry, header};
use super::{MAX_OBJECTS, PdfError};

/// A `/Prev` chain has at most this many sections.
const MAX_SECTIONS: usize = 1024;
/// `startxref` is looked for in this many final bytes.
const TAIL: u64 = 4096;

/// A malformed part is a broken cross-reference, to be rebuilt; a cap or
/// the clock still ends the call.
pub(super) fn soft<T>(read: Result<T, PdfError>) -> Result<Option<T>, PdfError> {
    match read {
        Ok(value) => Ok(Some(value)),
        Err(PdfError::Malformed) => Ok(None),
        Err(other) => Err(other),
    }
}

impl Doc<'_> {
    /// The cross-reference the file states: `false` when it is broken and
    /// must be rebuilt, an error when its `/Prev` chain repeats.
    pub(super) fn load(&mut self) -> Result<bool, PdfError> {
        let Some(mut next) = self.startxref()? else {
            return Ok(false);
        };
        let mut seen = HashSet::new();
        let mut newest: Option<Dict> = None;
        loop {
            if !seen.insert(next) || seen.len() > MAX_SECTIONS {
                return Err(PdfError::Malformed);
            }
            let Some(trailer) = soft(self.section(next))? else {
                return Ok(false);
            };
            self.saw(&trailer)?;
            if trailer
                .int(b"Size")
                .is_some_and(|size| size > i64::from(MAX_OBJECTS))
            {
                return Err(PdfError::TooLarge);
            }
            if let Some(stream) = trailer
                .int(b"XRefStm")
                .and_then(|at| u64::try_from(at).ok())
            {
                let Some(hybrid) = soft(self.section(stream))? else {
                    return Ok(false);
                };
                self.saw(&hybrid)?;
            }
            let prev = trailer.int(b"Prev").and_then(|at| u64::try_from(at).ok());
            newest.get_or_insert(trailer);
            match prev {
                Some(prev) => next = prev,
                None => break,
            }
        }
        match newest.filter(|trailer| trailer.get(b"Root").is_some()) {
            Some(trailer) => {
                self.trailer = trailer;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    fn startxref(&mut self) -> Result<Option<u64>, PdfError> {
        let size = self.blocks.size;
        let from = size.saturating_sub(TAIL);
        let tail = self.blocks.read(from, size - from)?;
        let Some(at) = tail.windows(9).rposition(|window| window == b"startxref") else {
            return Ok(None);
        };
        let mut lexer = self.lexer(from + at as u64 + 9);
        Ok(match soft(lexer.token())? {
            Some(Token::Int(offset)) => u64::try_from(offset).ok().filter(|at| *at < size),
            _ => None,
        })
    }

    /// One section at `at`, its entries added where no newer one stands;
    /// answers its trailer (a stream's dictionary).
    fn section(&mut self, at: u64) -> Result<Dict, PdfError> {
        let mut lexer = self.lexer(at);
        match lexer.token()? {
            Token::Word(word) if word == b"xref" => {
                let pos = lexer.pos;
                self.table(pos)
            }
            Token::Int(_) => self.xref_stream(at),
            _ => Err(PdfError::Malformed),
        }
    }

    fn table(&mut self, pos: u64) -> Result<Dict, PdfError> {
        let mut found = Vec::new();
        let mut lexer = self.lexer(pos);
        let trailer = loop {
            match lexer.token()? {
                Token::Word(word) if word == b"trailer" => match lexer.object(0)? {
                    Obj::Dict(trailer) => break trailer,
                    _ => return Err(PdfError::Malformed),
                },
                Token::Int(start) => {
                    let Token::Int(count) = lexer.token()? else {
                        return Err(PdfError::Malformed);
                    };
                    let (Ok(start), Ok(count)) = (u32::try_from(start), u32::try_from(count))
                    else {
                        return Err(PdfError::Malformed);
                    };
                    if start.checked_add(count).is_none_or(|end| end > MAX_OBJECTS)
                        || found.len() + count as usize > MAX_OBJECTS as usize
                    {
                        return Err(PdfError::TooLarge);
                    }
                    for number in start..start + count {
                        let (Token::Int(offset), Token::Int(generation), Token::Word(kind)) =
                            (lexer.token()?, lexer.token()?, lexer.token()?)
                        else {
                            return Err(PdfError::Malformed);
                        };
                        let generation =
                            u32::try_from(generation).map_err(|_| PdfError::Malformed)?;
                        let entry = match (kind.as_slice(), u64::try_from(offset)) {
                            (b"n", Ok(offset)) if offset > 0 => Entry::At { offset, generation },
                            (b"n" | b"f", _) => Entry::Free,
                            _ => return Err(PdfError::Malformed),
                        };
                        found.push((number, entry));
                    }
                }
                _ => return Err(PdfError::Malformed),
            }
        };
        for (number, entry) in found {
            self.insert(number, entry)?;
        }
        Ok(trailer)
    }

    fn xref_stream(&mut self, at: u64) -> Result<Dict, PdfError> {
        // Its dictionary is checked before its rows are decoded, or tried.
        let mut lexer = self.lexer(at);
        header(&mut lexer, None)?;
        if let Obj::Dict(dict) = lexer.object(0)? {
            self.saw(&dict)?;
        }
        let (dict, data) = self.stream(at, None)?;
        let widths: Vec<usize> = match dict.get(b"W") {
            Some(Obj::Array(items)) if items.len() == 3 => items
                .iter()
                .map(|item| match item.int() {
                    Some(width @ 0..=8) => Ok(width as usize),
                    _ => Err(PdfError::Malformed),
                })
                .collect::<Result<_, _>>()?,
            _ => return Err(PdfError::Malformed),
        };
        let size = dict.int(b"Size").ok_or(PdfError::Malformed)?;
        if size > i64::from(MAX_OBJECTS) {
            return Err(PdfError::TooLarge);
        }
        let ranges: Vec<(u32, u32)> = match dict.get(b"Index") {
            Some(Obj::Array(items)) => items
                .chunks(2)
                .map(|pair| match pair {
                    [Obj::Int(start), Obj::Int(count)] => {
                        Ok((u32::try_from(*start), u32::try_from(*count)))
                    }
                    _ => Err(PdfError::Malformed),
                })
                .map(|pair| match pair? {
                    (Ok(start), Ok(count)) => Ok((start, count)),
                    _ => Err(PdfError::Malformed),
                })
                .collect::<Result<_, _>>()?,
            _ => vec![(0, u32::try_from(size).map_err(|_| PdfError::Malformed)?)],
        };
        let total = ranges
            .iter()
            .try_fold(0u32, |total, (start, count)| {
                start
                    .checked_add(*count)
                    .filter(|end| *end <= MAX_OBJECTS)
                    .and_then(|_| total.checked_add(*count))
            })
            .filter(|total| *total <= MAX_OBJECTS)
            .ok_or(PdfError::TooLarge)?;
        let width: usize = widths.iter().sum();
        if width == 0 || data.len() < total as usize * width {
            return Err(PdfError::Malformed);
        }
        let mut rows = data.chunks_exact(width);
        for (start, count) in ranges {
            for number in start..start + count {
                let row = rows.next().ok_or(PdfError::Malformed)?;
                let (kind, rest) = row.split_at(widths[0]);
                let (second, third) = rest.split_at(widths[1]);
                let kind = if widths[0] == 0 { 1 } else { field(kind) };
                let entry = match (kind, field(second), field(third)) {
                    (1, offset, generation) if offset > 0 => Entry::At {
                        offset,
                        generation: u32::try_from(generation).map_err(|_| PdfError::Malformed)?,
                    },
                    (2, stream, index) => Entry::In {
                        stream: u32::try_from(stream).map_err(|_| PdfError::Malformed)?,
                        index: u32::try_from(index).map_err(|_| PdfError::Malformed)?,
                    },
                    _ => Entry::Free,
                };
                self.insert(number, entry)?;
            }
        }
        Ok(dict)
    }
}

fn field(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .fold(0u64, |value, byte| value << 8 | u64::from(*byte))
}
