//! PDF tokens and objects, read with depth, size and fuel bounds
//! (docs/guidelines/envelopes.md E10; docs/guidelines/text.md T6).
//!
//! Only what the page tree, the cross-reference and link annotations need
//! is kept: a string at most a little more than a link may be, and every
//! byte read spends fuel. Decoded stream bytes are counted per call.

use std::cell::Cell;
use std::time::Instant;

use super::strings::number;
use super::{Limits, MAX_DEPTH, PdfError};

/// An array or dictionary holds at most this many items.
pub(super) const MAX_ITEMS: usize = 65_536;
/// A string keeps at most one byte more than this, so a longer one is seen
/// as too long without being held.
pub(super) const MAX_STRING: usize = super::MAX_LINK_BYTES;
const MAX_WORD: usize = 64;
/// The clock is read again after at most this many units of work.
const CLOCK_EVERY: u64 = 4096;

/// The fuel, the clock and the decoded bytes one call shares.
pub(super) struct Budget {
    fuel: Cell<u64>,
    /// Units spent since the clock was last read.
    since: Cell<u64>,
    deadline: Instant,
    /// One stream decodes to at most this many bytes.
    inflated: usize,
    /// What every stream of the call may still read and decode, together.
    decoded: Cell<usize>,
}

impl Budget {
    pub(super) fn new(limits: Limits) -> Self {
        let now = Instant::now();
        Self {
            fuel: Cell::new(limits.fuel),
            since: Cell::new(0),
            deadline: now.checked_add(limits.clock).unwrap_or(now),
            inflated: limits.inflated,
            decoded: Cell::new(limits.decoded),
        }
    }

    /// Reads the clock: past the deadline, the call is over.
    pub(super) fn check(&self) -> Result<(), PdfError> {
        self.since.set(0);
        if Instant::now() >= self.deadline {
            return Err(PdfError::Timeout);
        }
        Ok(())
    }

    /// Spends `units` of fuel, reading the clock once enough work was done.
    pub(super) fn spend(&self, units: u64) -> Result<(), PdfError> {
        let left = self
            .fuel
            .get()
            .checked_sub(units)
            .ok_or(PdfError::Timeout)?;
        self.fuel.set(left);
        let since = self.since.get().saturating_add(units);
        if since >= CLOCK_EVERY {
            return self.check();
        }
        self.since.set(since);
        Ok(())
    }

    /// How many more bytes a stream that decoded `so_far` may add: its own
    /// cap and what the call has left, whichever is less.
    pub(super) fn room(&self, so_far: usize) -> usize {
        self.inflated.saturating_sub(so_far).min(self.decoded.get())
    }

    /// Counts `bytes` just read or decoded against the call's allowance.
    pub(super) fn hold(&self, bytes: usize) -> Result<(), PdfError> {
        let left = self
            .decoded
            .get()
            .checked_sub(bytes)
            .ok_or(PdfError::TooLarge)?;
        self.decoded.set(left);
        Ok(())
    }
}

/// Bytes the lexer reads one at a time: a file through its block cache, or
/// a decoded stream in memory.
pub(super) trait Bytes {
    fn at(&mut self, pos: u64) -> Result<Option<u8>, PdfError>;
}

pub(super) struct Mem<'a>(pub &'a [u8]);

impl Bytes for Mem<'_> {
    fn at(&mut self, pos: u64) -> Result<Option<u8>, PdfError> {
        Ok(usize::try_from(pos)
            .ok()
            .and_then(|pos| self.0.get(pos))
            .copied())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Obj {
    Null,
    Bool(bool),
    Int(i64),
    Real(f64),
    Str(Vec<u8>),
    Name(Vec<u8>),
    Array(Vec<Obj>),
    Dict(Dict),
    /// An object number and generation.
    Ref(u32, u32),
}

impl Obj {
    pub(super) fn int(&self) -> Option<i64> {
        match self {
            Obj::Int(value) => Some(*value),
            _ => None,
        }
    }

    pub(super) fn name(&self) -> Option<&[u8]> {
        match self {
            Obj::Name(name) => Some(name),
            _ => None,
        }
    }
}

/// A dictionary in source order; a repeated key answers its first value,
/// where PDF.js reads its last: see [`Dict::conflicts`].
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Dict(pub Vec<(Vec<u8>, Obj)>);

impl Dict {
    /// Every value `key` has, in source order.
    pub(super) fn all<'d>(&'d self, key: &'d [u8]) -> impl Iterator<Item = &'d Obj> + 'd {
        self.0
            .iter()
            .filter(move |(name, _)| name.as_slice() == key)
            .map(|(_, value)| value)
    }

    /// Whether a key repeats with another value, so this reader and PDF.js
    /// would read the dictionary differently.
    pub(super) fn conflicts(&self) -> bool {
        let mut first = std::collections::HashMap::with_capacity(self.0.len());
        self.0
            .iter()
            .any(|(name, value)| *first.entry(name.as_slice()).or_insert(value) != value)
    }

    pub(super) fn get(&self, key: &[u8]) -> Option<&Obj> {
        self.0
            .iter()
            .find(|(name, _)| name.as_slice() == key)
            .map(|(_, value)| value)
    }

    pub(super) fn int(&self, key: &[u8]) -> Option<i64> {
        self.get(key).and_then(Obj::int)
    }

    pub(super) fn name(&self, key: &[u8]) -> Option<&[u8]> {
        self.get(key).and_then(Obj::name)
    }
}

#[derive(Debug, PartialEq)]
pub(super) enum Token {
    Int(i64),
    Real(f64),
    Name(Vec<u8>),
    Str(Vec<u8>),
    DictOpen,
    DictClose,
    ArrayOpen,
    ArrayClose,
    Word(Vec<u8>),
    End,
}

pub(super) fn is_space(byte: u8) -> bool {
    matches!(byte, 0 | b'\t' | b'\n' | 0x0c | b'\r' | b' ')
}

fn is_delimiter(byte: u8) -> bool {
    matches!(
        byte,
        b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
    )
}

fn regular(byte: u8) -> bool {
    !is_space(byte) && !is_delimiter(byte)
}

pub(super) struct Lexer<'b, B: Bytes + ?Sized> {
    pub bytes: &'b mut B,
    pub pos: u64,
    budget: &'b Budget,
    pub(super) cap: usize,
}

// String, name and number handling is in `strings.rs`.

impl<'b, B: Bytes + ?Sized> Lexer<'b, B> {
    pub(super) fn new(bytes: &'b mut B, pos: u64, budget: &'b Budget) -> Self {
        Self {
            bytes,
            pos,
            budget,
            cap: MAX_STRING,
        }
    }

    pub(super) fn peek(&mut self) -> Result<Option<u8>, PdfError> {
        self.bytes.at(self.pos)
    }

    pub(super) fn bump(&mut self) -> Result<Option<u8>, PdfError> {
        self.budget.spend(1)?;
        let byte = self.bytes.at(self.pos)?;
        if byte.is_some() {
            self.pos += 1;
        }
        Ok(byte)
    }

    fn skip_space(&mut self) -> Result<(), PdfError> {
        while let Some(byte) = self.peek()? {
            if is_space(byte) {
                self.bump()?;
            } else if byte == b'%' {
                while let Some(byte) = self.bump()? {
                    if matches!(byte, b'\r' | b'\n') {
                        break;
                    }
                }
            } else {
                break;
            }
        }
        Ok(())
    }

    /// Past the end of line that follows the `stream` keyword.
    pub(super) fn stream_start(&mut self) -> Result<u64, PdfError> {
        if self.peek()? == Some(b'\r') {
            self.bump()?;
        }
        if self.peek()? == Some(b'\n') {
            self.bump()?;
        }
        Ok(self.pos)
    }

    pub(super) fn token(&mut self) -> Result<Token, PdfError> {
        self.skip_space()?;
        let Some(byte) = self.peek()? else {
            return Ok(Token::End);
        };
        match byte {
            b'<' => {
                self.bump()?;
                if self.peek()? == Some(b'<') {
                    self.bump()?;
                    return Ok(Token::DictOpen);
                }
                self.hex_string()
            }
            b'>' => {
                self.bump()?;
                if self.bump()? == Some(b'>') {
                    return Ok(Token::DictClose);
                }
                Err(PdfError::Malformed)
            }
            b'[' | b']' | b'{' | b'}' => {
                self.bump()?;
                Ok(match byte {
                    b'[' => Token::ArrayOpen,
                    b']' => Token::ArrayClose,
                    _ => Token::Word(vec![byte]),
                })
            }
            b'(' => self.literal(),
            b'/' => self.name(),
            b')' => Err(PdfError::Malformed),
            _ => {
                let word = self.word()?;
                Ok(number(&word).unwrap_or(Token::Word(word)))
            }
        }
    }

    pub(super) fn word(&mut self) -> Result<Vec<u8>, PdfError> {
        let mut word = Vec::new();
        while let Some(byte) = self.peek()?.filter(|byte| regular(*byte)) {
            if word.len() == MAX_WORD {
                return Err(PdfError::Malformed);
            }
            word.push(byte);
            self.bump()?;
        }
        Ok(word)
    }

    /// One object; `int int R` is a reference.
    pub(super) fn object(&mut self, depth: usize) -> Result<Obj, PdfError> {
        let token = self.token()?;
        self.value(token, depth)
    }

    fn value(&mut self, token: Token, depth: usize) -> Result<Obj, PdfError> {
        if depth > MAX_DEPTH {
            return Err(PdfError::Malformed);
        }
        Ok(match token {
            Token::Int(number) => self.reference(number)?.unwrap_or(Obj::Int(number)),
            Token::Real(value) => Obj::Real(value),
            Token::Name(name) => Obj::Name(name),
            Token::Str(text) => Obj::Str(text),
            Token::DictOpen => Obj::Dict(self.dict(depth + 1)?),
            Token::ArrayOpen => {
                let mut items = Vec::new();
                loop {
                    match self.token()? {
                        Token::ArrayClose => break Obj::Array(items),
                        Token::End => return Err(PdfError::Malformed),
                        token => {
                            if items.len() == MAX_ITEMS {
                                return Err(PdfError::TooLarge);
                            }
                            items.push(self.value(token, depth + 1)?);
                        }
                    }
                }
            }
            Token::Word(word) => match word.as_slice() {
                b"true" => Obj::Bool(true),
                b"false" => Obj::Bool(false),
                b"null" => Obj::Null,
                _ => return Err(PdfError::Malformed),
            },
            Token::DictClose | Token::ArrayClose | Token::End => {
                return Err(PdfError::Malformed);
            }
        })
    }

    pub(super) fn dict(&mut self, depth: usize) -> Result<Dict, PdfError> {
        if depth > MAX_DEPTH {
            return Err(PdfError::Malformed);
        }
        let mut entries = Vec::new();
        loop {
            match self.token()? {
                Token::DictClose => return Ok(Dict(entries)),
                Token::Name(key) => {
                    if entries.len() == MAX_ITEMS {
                        return Err(PdfError::TooLarge);
                    }
                    let value = self.object(depth + 1)?;
                    entries.push((key, value));
                }
                _ => return Err(PdfError::Malformed),
            }
        }
    }

    /// After `number`: ` gen R` makes it a reference; otherwise nothing
    /// more is read.
    fn reference(&mut self, number: i64) -> Result<Option<Obj>, PdfError> {
        let Ok(number) = u32::try_from(number) else {
            return Ok(None);
        };
        let save = self.pos;
        let found = match self.token()? {
            Token::Int(generation) => match u32::try_from(generation) {
                Ok(generation) if matches!(self.token()?, Token::Word(word) if word == b"R") => {
                    Some(Obj::Ref(number, generation))
                }
                _ => None,
            },
            _ => None,
        };
        if found.is_none() {
            self.pos = save;
        }
        Ok(found)
    }
}
