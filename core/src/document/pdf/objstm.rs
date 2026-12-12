//! Object streams: decoded once, their member table read within its
//! bounds, and kept while the streams kept hold at most 64 MiB as
//! allocated (docs/guidelines/envelopes.md E10; text.md T6).

use std::rc::Rc;

use super::lexer::{Lexer, Mem, Token};
use super::reader::{Doc, Entry, MAX_NESTING};
use super::{MAX_OBJECTS, PdfError};

/// Decoded object streams are kept up to this many bytes together.
const KEEP_STREAM_BYTES: usize = 64 * 1024 * 1024;

pub(super) struct ObjStm {
    pub(super) data: Vec<u8>,
    pub(super) first: u64,
    pub(super) members: Vec<(u32, u64)>,
}

impl ObjStm {
    /// The bytes it holds allocated, as the cache counts them.
    fn held(&self) -> usize {
        self.data.capacity() + self.members.capacity() * std::mem::size_of::<(u32, u64)>()
    }
}

impl Doc<'_> {
    /// Object stream `number`, decoded once and kept while the streams
    /// kept hold at most [`KEEP_STREAM_BYTES`].
    pub(super) fn object_stream(&mut self, number: u32) -> Result<Rc<ObjStm>, PdfError> {
        if let Some((_, held)) = self.streams.iter().find(|(at, _)| *at == number) {
            return Ok(Rc::clone(held));
        }
        let Some(Entry::At { offset: at, .. }) = self.entries.get(&number).copied() else {
            return Err(PdfError::Malformed);
        };
        if self.nesting >= MAX_NESTING {
            return Err(PdfError::Malformed);
        }
        self.nesting += 1;
        let read = self.stream(at, Some(number));
        self.nesting -= 1;
        let (dict, mut data) = read?;
        data.shrink_to_fit();
        let count = dict.int(b"N").and_then(|count| u32::try_from(count).ok());
        let first = dict
            .int(b"First")
            .and_then(|first| u64::try_from(first).ok());
        let (Some(count), Some(first)) = (count, first) else {
            return Err(PdfError::Malformed);
        };
        if count > MAX_OBJECTS || first > data.len() as u64 {
            return Err(PdfError::Malformed);
        }
        let mut members = Vec::new();
        {
            let mut bytes = Mem(&data[..first as usize]);
            let mut lexer = Lexer::new(&mut bytes, 0, &self.budget);
            for _ in 0..count {
                let (Token::Int(member), Token::Int(offset)) = (lexer.token()?, lexer.token()?)
                else {
                    return Err(PdfError::Malformed);
                };
                let member = u32::try_from(member).map_err(|_| PdfError::Malformed)?;
                let offset = u64::try_from(offset).map_err(|_| PdfError::Malformed)?;
                members.push((member, offset));
            }
        }
        let held = Rc::new(ObjStm {
            data,
            first,
            members,
        });
        let mut kept: usize = self.streams.iter().map(|(_, kept)| kept.held()).sum();
        while kept + held.held() > KEEP_STREAM_BYTES && !self.streams.is_empty() {
            let (_, oldest) = self.streams.remove(0);
            kept -= oldest.held();
        }
        if held.held() <= KEEP_STREAM_BYTES {
            self.streams.push((number, Rc::clone(&held)));
        }
        Ok(held)
    }
}
