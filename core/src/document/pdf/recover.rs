//! The bounded scan that rebuilds a broken cross-reference as PDF.js does
//! (docs/guidelines/envelopes.md E10; docs/guidelines/text.md T6): every
//! `number generation obj`, later ones replacing earlier, the `/XRef`,
//! `/ObjStm` and `/Catalog` marks anywhere after an object's head, and
//! every `trailer`. Each byte scanned spends fuel.
//!
//! Encryption is ruled out, never assumed away: every trailer and every
//! object marked `/XRef` is read for `/Encrypt`, and one whose dictionary
//! does not parse leaves the file malformed (protected, when encryption
//! was seen), never readable as clear.

use std::collections::HashSet;

use super::lexer::{Bytes, Dict, Obj, Token, is_space};
use super::reader::{Doc, Entry, ends_word, header};
use super::xref::soft;
use super::{MAX_OBJECTS, PdfError};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Found {
    ObjStm,
    XRef,
    Catalog,
}

/// A scan keeps at most this many `trailer` keywords.
const MAX_TRAILERS: usize = 4096;

/// The marks PDF.js looks for in an object, each before a byte below `@`.
const MARKS: [(&[u8], Found); 3] = [
    (b"/ObjStm", Found::ObjStm),
    (b"/XRef", Found::XRef),
    (b"/Catalog", Found::Catalog),
];

impl Doc<'_> {
    /// Rebuilds the cross-reference from every object head and the last
    /// `trailer` with a root, as PDF.js recovers: later objects replace
    /// earlier ones, then object streams add their members. Encryption
    /// seen before is kept.
    pub(super) fn recover(&mut self) -> Result<(), PdfError> {
        self.entries.clear();
        self.forget_streams();
        self.recovered = true;
        self.trailer = Dict::default();
        let size = self.blocks.size;
        let mut trailers = Vec::new();
        // Each mark once per object, by the object's head and kind.
        let mut found: Vec<(u32, u64, Found)> = Vec::new();
        let mut marked = HashSet::new();
        let mut current: Option<(u32, u64)> = None;
        let mut previous = None;
        let mut at = 0;
        while at < size {
            self.budget.spend(1)?;
            let byte = self.blocks.at(at)?.unwrap_or(0);
            if ends_word(previous)
                && byte.is_ascii_digit()
                && let Some((number, generation, after)) = self.object_head(at)?
            {
                if !self.entries.contains_key(&number) && self.entries.len() >= MAX_OBJECTS as usize
                {
                    return Err(PdfError::TooLarge);
                }
                self.entries.insert(
                    number,
                    Entry::At {
                        offset: at,
                        generation,
                    },
                );
                current = Some((number, at));
                previous = Some(b'j');
                at = after;
                continue;
            }
            if byte == b'/'
                && let Some((number, head)) = current
                && let Some(kind) = self.mark(at)?
                && marked.insert((head, kind))
            {
                if found.len() == MAX_OBJECTS as usize {
                    return Err(PdfError::TooLarge);
                }
                found.push((number, head, kind));
            } else if ends_word(previous) && byte == b't' && self.word_at(at, b"trailer")? {
                if trailers.len() == MAX_TRAILERS {
                    return Err(PdfError::TooLarge);
                }
                trailers.push(at + 7);
            }
            previous = Some(byte);
            at += 1;
        }
        let mut chosen = None;
        let mut unread = false;
        for at in trailers {
            let mut lexer = self.lexer(at);
            if soft(lexer.token())? != Some(Token::DictOpen) {
                continue;
            }
            match soft(lexer.dict(1))? {
                Some(dict) => {
                    self.saw(&dict)?;
                    if dict.get(b"Root").is_some() {
                        chosen = Some(dict);
                    }
                }
                None => unread = true,
            }
        }
        for (_, head, kind) in &found {
            if *kind != Found::XRef {
                continue;
            }
            let mut lexer = self.lexer(*head);
            let read = header(&mut lexer, None).and_then(|_| lexer.object(0));
            match soft(read)? {
                Some(Obj::Dict(dict)) => self.saw(&dict)?,
                Some(_) => {}
                None => unread = true,
            }
        }
        // A trailer or cross-reference stream this reader cannot parse may
        // name a key PDF.js would use.
        if unread {
            return Err(PdfError::Malformed);
        }
        let trailer = match chosen {
            Some(trailer) => trailer,
            None => self.root_from(&found)?.ok_or(PdfError::Malformed)?,
        };
        for (number, _, kind) in &found {
            if *kind != Found::ObjStm {
                continue;
            }
            let Some(held) = soft(self.object_stream(*number))? else {
                continue;
            };
            for (index, (member, _)) in held.members.iter().enumerate() {
                let index = u32::try_from(index).map_err(|_| PdfError::Malformed)?;
                self.insert(
                    *member,
                    Entry::In {
                        stream: *number,
                        index,
                    },
                )?;
            }
        }
        self.trailer = trailer;
        Ok(())
    }

    /// Without a `trailer`: the newest cross-reference stream's dictionary
    /// with a root, else a dictionary naming the newest catalog.
    fn root_from(&mut self, found: &[(u32, u64, Found)]) -> Result<Option<Dict>, PdfError> {
        for (number, _, kind) in found.iter().rev() {
            if *kind == Found::XRef
                && let Some(Obj::Dict(dict)) = soft(self.get(*number))?
                && dict.get(b"Root").is_some()
            {
                return Ok(Some(dict));
            }
        }
        for (number, _, kind) in found.iter().rev() {
            if *kind == Found::Catalog
                && let Some(Obj::Dict(dict)) = soft(self.get(*number))?
                && dict.name(b"Type") == Some(b"Catalog")
            {
                return Ok(Some(Dict(vec![(b"Root".to_vec(), Obj::Ref(*number, 0))])));
            }
        }
        Ok(None)
    }

    /// Which mark, if any, starts at `at`.
    fn mark(&mut self, at: u64) -> Result<Option<Found>, PdfError> {
        for (mark, kind) in MARKS {
            if self.word_at(at, mark)?
                && self
                    .blocks
                    .at(at + mark.len() as u64)?
                    .is_none_or(|next| next < b'@')
            {
                return Ok(Some(kind));
            }
        }
        Ok(None)
    }

    /// Whether `word` is written at `at`.
    fn word_at(&mut self, at: u64, word: &[u8]) -> Result<bool, PdfError> {
        for (offset, expected) in (0u64..).zip(word) {
            if self.blocks.at(at + offset)? != Some(*expected) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// `number generation obj` at `at`: its number, its generation and
    /// where it ends.
    fn object_head(&mut self, at: u64) -> Result<Option<(u32, u32, u64)>, PdfError> {
        self.budget.spend(1)?;
        let mut pos = at;
        let Some(number) = self.digits(10, &mut pos)? else {
            return Ok(None);
        };
        if !self.space(&mut pos)? {
            return Ok(None);
        }
        let Some(generation) = self.digits(5, &mut pos)? else {
            return Ok(None);
        };
        if !self.space(&mut pos)? || !self.word_at(pos, b"obj")? {
            return Ok(None);
        }
        if !ends_word(self.blocks.at(pos + 3)?) {
            return Ok(None);
        }
        let (Ok(number), Ok(generation)) = (u32::try_from(number), u32::try_from(generation))
        else {
            return Ok(None);
        };
        Ok(Some((number, generation, pos + 3)))
    }

    fn digits(&mut self, limit: usize, pos: &mut u64) -> Result<Option<u64>, PdfError> {
        let mut value = 0u64;
        let mut count = 0;
        while let Some(byte) = self.blocks.at(*pos)?.filter(u8::is_ascii_digit) {
            count += 1;
            if count > limit {
                return Ok(None);
            }
            value = value * 10 + u64::from(byte - b'0');
            *pos += 1;
        }
        Ok((count > 0).then_some(value))
    }

    fn space(&mut self, pos: &mut u64) -> Result<bool, PdfError> {
        let start = *pos;
        while self.blocks.at(*pos)?.is_some_and(is_space) {
            self.budget.spend(1)?;
            *pos += 1;
        }
        Ok(*pos > start)
    }
}
