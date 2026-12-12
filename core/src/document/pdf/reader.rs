//! A PDF's objects through its cross-reference: a block cache over the
//! verified file, indirect objects and streams whose bytes are counted
//! before they are read (docs/guidelines/envelopes.md E10; text.md T6).
//!
//! The cross-reference is in `xref.rs`, its recovery in `recover.rs`,
//! object streams in `objstm.rs` and a stream's filters in `decode.rs`.
//! Nothing here decrypts: an `/Encrypt` entry only marks the file
//! protected.

use std::collections::HashMap;
use std::rc::Rc;

use super::decode::decode;
use super::lexer::{Budget, Bytes, Dict, Lexer, Mem, Obj, Token, is_space};
use super::objstm::ObjStm;
use super::{Limits, MAX_INFLATED, MAX_OBJECTS, PdfError, RandomRead};
use crate::media::MAX_SEALED;

const BLOCK: u64 = 256 * 1024;
const KEEP_BLOCKS: usize = 16;
/// Object streams load inside one another at most this deep, so a
/// `/Length` that names its own stream ends.
pub(super) const MAX_NESTING: u32 = 4;

/// The file in blocks, a few kept.
pub(super) struct Blocks<'a> {
    src: &'a dyn RandomRead,
    pub size: u64,
    held: Vec<(u64, Vec<u8>)>,
}

impl Blocks<'_> {
    fn block(&mut self, index: u64) -> Result<&[u8], PdfError> {
        let found = self.held.iter().position(|(at, _)| *at == index);
        let position = match found {
            Some(position) => position,
            None => {
                let start = index * BLOCK;
                let length = BLOCK.min(self.size.saturating_sub(start)) as usize;
                let mut bytes = vec![0; length];
                self.src.read_at(start, &mut bytes)?;
                if self.held.len() == KEEP_BLOCKS {
                    self.held.remove(0);
                }
                self.held.push((index, bytes));
                self.held.len() - 1
            }
        };
        // The most recent block answers first next time.
        let last = self.held.len() - 1;
        self.held.swap(position, last);
        Ok(&self.held[last].1)
    }

    /// `length` bytes from `start`, which must lie inside the file.
    pub(super) fn read(&mut self, start: u64, length: u64) -> Result<Vec<u8>, PdfError> {
        let end = start.checked_add(length).ok_or(PdfError::Malformed)?;
        if end > self.size {
            return Err(PdfError::Malformed);
        }
        let mut out = Vec::with_capacity(length as usize);
        let mut at = start;
        while at < end {
            let block = self.block(at / BLOCK)?;
            let from = (at % BLOCK) as usize;
            let to = block.len().min(from + (end - at) as usize);
            out.extend_from_slice(block.get(from..to).ok_or(PdfError::Malformed)?);
            at += (to - from) as u64;
        }
        Ok(out)
    }
}

impl Bytes for Blocks<'_> {
    fn at(&mut self, pos: u64) -> Result<Option<u8>, PdfError> {
        if pos >= self.size {
            return Ok(None);
        }
        let block = self.block(pos / BLOCK)?;
        Ok(block.get((pos % BLOCK) as usize).copied())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Entry {
    Free,
    At { offset: u64, generation: u32 },
    In { stream: u32, index: u32 },
}

pub(super) struct Doc<'a> {
    pub(super) blocks: Blocks<'a>,
    pub(super) budget: Budget,
    pub(super) entries: HashMap<u32, Entry>,
    pub(super) trailer: Dict,
    pub(super) recovered: bool,
    /// Some trailer or cross-reference stream the file holds named an
    /// encryption dictionary; once seen, never forgotten.
    pub(super) encrypted: bool,
    pub(super) streams: Vec<(u32, Rc<ObjStm>)>,
    pub(super) nesting: u32,
}

impl<'a> Doc<'a> {
    /// A PDF's header checked; [`Doc::index`] reads its cross-reference.
    pub(super) fn new(src: &'a dyn RandomRead, limits: Limits) -> Result<Self, PdfError> {
        let size = src.size();
        if size == 0 {
            return Err(PdfError::Malformed);
        }
        if size > MAX_SEALED {
            return Err(PdfError::TooLarge);
        }
        let mut doc = Doc {
            blocks: Blocks {
                src,
                size,
                held: Vec::new(),
            },
            budget: Budget::new(limits),
            entries: HashMap::new(),
            trailer: Dict::default(),
            recovered: false,
            encrypted: false,
            streams: Vec::new(),
            nesting: 0,
        };
        doc.budget.check()?;
        let head = doc.blocks.read(0, size.min(1024))?;
        if !head.windows(5).any(|window| window == b"%PDF-") {
            return Err(PdfError::Malformed);
        }
        Ok(doc)
    }

    /// The file's cross-reference, read or recovered. On an error, what
    /// was seen of encryption stays known to [`Doc::protected`].
    pub(super) fn index(&mut self) -> Result<(), PdfError> {
        if !self.load()? {
            self.recover()?;
        }
        Ok(())
    }

    pub(super) fn forget_streams(&mut self) {
        self.streams.clear();
    }

    pub(super) fn protected(&self) -> bool {
        self.encrypted || names_encrypt(&self.trailer)
    }

    /// Notes a trailer or cross-reference stream dictionary the file holds:
    /// one that repeats a key with another value is read one way here and
    /// another by PDF.js, so it is malformed.
    pub(super) fn saw(&mut self, dict: &Dict) -> Result<(), PdfError> {
        self.encrypted |= names_encrypt(dict);
        if dict.conflicts() {
            return Err(PdfError::Malformed);
        }
        Ok(())
    }

    /// Runs `read` once more over a recovered cross-reference when the one
    /// the file states leads nowhere; an encrypted file that still cannot
    /// be read is protected, not malformed.
    pub(super) fn retrying<T>(
        &mut self,
        read: impl Fn(&mut Self) -> Result<T, PdfError>,
    ) -> Result<T, PdfError> {
        let result = match read(self) {
            Err(PdfError::Malformed) if !self.recovered => self.recover().and_then(|()| read(self)),
            other => other,
        };
        match result {
            Err(PdfError::Malformed) if self.protected() => Err(PdfError::Encrypted),
            other => other,
        }
    }

    pub(super) fn lexer(&mut self, at: u64) -> Lexer<'_, Blocks<'a>> {
        Lexer::new(&mut self.blocks, at, &self.budget)
    }

    pub(super) fn insert(&mut self, number: u32, entry: Entry) -> Result<(), PdfError> {
        if self.entries.len() >= MAX_OBJECTS as usize && !self.entries.contains_key(&number) {
            return Err(PdfError::TooLarge);
        }
        self.entries.entry(number).or_insert(entry);
        Ok(())
    }

    /// Object `number`, or null when the file holds no such object.
    pub(super) fn get(&mut self, number: u32) -> Result<Obj, PdfError> {
        self.budget.spend(16)?;
        match self.entries.get(&number).copied() {
            None | Some(Entry::Free) => Ok(Obj::Null),
            Some(Entry::At { offset, .. }) => {
                let mut lexer = self.lexer(offset);
                header(&mut lexer, Some(number))?;
                lexer.object(0)
            }
            Some(Entry::In { stream, index }) => {
                let held = self.object_stream(stream)?;
                let (member, offset) = *held
                    .members
                    .get(index as usize)
                    .ok_or(PdfError::Malformed)?;
                if member != number {
                    return Err(PdfError::Malformed);
                }
                let mut bytes = Mem(&held.data);
                Lexer::new(&mut bytes, held.first + offset, &self.budget).object(0)
            }
        }
    }

    /// Whether `number generation R` names the object the file holds as
    /// PDF.js checks it: the same generation in the cross-reference and in
    /// the object's own head, or 0 for one in an object stream.
    pub(super) fn generation_holds(
        &mut self,
        number: u32,
        generation: u32,
    ) -> Result<bool, PdfError> {
        Ok(match self.entries.get(&number).copied() {
            Some(Entry::At {
                offset,
                generation: listed,
            }) if listed == generation => {
                let mut lexer = self.lexer(offset);
                match header(&mut lexer, Some(number)) {
                    Ok((_, found)) => found == i64::from(generation),
                    Err(PdfError::Malformed) => false,
                    Err(other) => return Err(other),
                }
            }
            Some(Entry::In { .. }) => generation == 0,
            _ => false,
        })
    }

    pub(super) fn resolve(&mut self, value: Obj) -> Result<Obj, PdfError> {
        match value {
            Obj::Ref(number, _) => self.get(number),
            other => Ok(other),
        }
    }

    pub(super) fn dict(&mut self, value: Obj) -> Result<Dict, PdfError> {
        match self.resolve(value)? {
            Obj::Dict(dict) => Ok(dict),
            _ => Err(PdfError::Malformed),
        }
    }

    /// The stream object at `at`: its dictionary and its decoded data.
    pub(super) fn stream(
        &mut self,
        at: u64,
        number: Option<u32>,
    ) -> Result<(Dict, Vec<u8>), PdfError> {
        let mut lexer = self.lexer(at);
        header(&mut lexer, number)?;
        let Obj::Dict(dict) = lexer.object(0)? else {
            return Err(PdfError::Malformed);
        };
        if lexer.token()? != Token::Word(b"stream".to_vec()) {
            return Err(PdfError::Malformed);
        }
        let start = lexer.stream_start()?;
        let length = match dict.get(b"Length").cloned() {
            Some(Obj::Ref(length, _)) if self.nesting < MAX_NESTING => {
                self.nesting += 1;
                let found = self.get(length);
                self.nesting -= 1;
                found?.int()
            }
            Some(Obj::Int(length)) => Some(length),
            _ => None,
        };
        let length = match length.and_then(|length| u64::try_from(length).ok()) {
            Some(length) if self.ends_stream(start.saturating_add(length))? => length,
            _ => self.find_end(start)?,
        };
        // Its bytes count before they are read, filtered or not.
        if length > self.budget.room(0) as u64 {
            return Err(PdfError::TooLarge);
        }
        self.budget.hold(length as usize)?;
        self.budget.spend(length / 64 + 1)?;
        let raw = self.blocks.read(start, length)?;
        let data = decode(&dict, raw, &self.budget)?;
        Ok((dict, data))
    }

    fn ends_stream(&mut self, at: u64) -> Result<bool, PdfError> {
        if at > self.blocks.size {
            return Ok(false);
        }
        let mut lexer = self.lexer(at);
        Ok(lexer.token()? == Token::Word(b"endstream".to_vec()))
    }

    /// Where the data ends when `/Length` is wrong: before `endstream` and
    /// the end of line that precedes it.
    fn find_end(&mut self, start: u64) -> Result<u64, PdfError> {
        const END: &[u8] = b"endstream";
        let limit = self
            .blocks
            .size
            .min(start.saturating_add(MAX_INFLATED as u64));
        let mut at = start;
        while at + END.len() as u64 <= limit {
            self.budget.spend(1)?;
            if self.blocks.at(at)? == Some(b'e') && self.blocks.read(at, END.len() as u64)? == END {
                let mut end = at;
                while end > start && matches!(self.blocks.at(end - 1)?, Some(b'\r' | b'\n')) {
                    end -= 1;
                }
                return Ok(end - start);
            }
            at += 1;
        }
        Err(PdfError::Malformed)
    }
}

/// `number generation obj`, the number checked when it is known; answers
/// the number and the generation.
pub(super) fn header<B: Bytes + ?Sized>(
    lexer: &mut Lexer<'_, B>,
    number: Option<u32>,
) -> Result<(u32, i64), PdfError> {
    let (Token::Int(found), Token::Int(generation), Token::Word(word)) =
        (lexer.token()?, lexer.token()?, lexer.token()?)
    else {
        return Err(PdfError::Malformed);
    };
    let found = u32::try_from(found).map_err(|_| PdfError::Malformed)?;
    if word != b"obj" || number.is_some_and(|number| number != found) {
        return Err(PdfError::Malformed);
    }
    Ok((found, generation))
}

/// Whether any `/Encrypt` entry of `dict` names an encryption dictionary:
/// PDF.js reads the last of repeated keys, this reader the first.
fn names_encrypt(dict: &Dict) -> bool {
    dict.all(b"Encrypt").any(|value| *value != Obj::Null)
}

/// Whether `byte` may end a keyword.
pub(super) fn ends_word(byte: Option<u8>) -> bool {
    byte.is_none_or(|byte| is_space(byte) || b"()<>[]{}/%".contains(&byte))
}
