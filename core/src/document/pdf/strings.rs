//! The text inside PDF tokens: literal strings and their escapes, hex
//! strings, names with `#` escapes, and numbers
//! (docs/guidelines/envelopes.md E10; docs/guidelines/text.md T6).
//!
//! A string keeps at most one byte more than the lexer's cap, a link's
//! length unless [`Lexer::keeping`] sets another, so a longer one is seen
//! as too long without being held; every byte read spends fuel through
//! the lexer.

use super::PdfError;
use super::lexer::{Bytes, Lexer, Token, is_space};

const MAX_NAME: usize = 256;

fn hex(byte: u8) -> Option<u8> {
    (byte as char).to_digit(16).map(|digit| digit as u8)
}

impl<B: Bytes + ?Sized> Lexer<'_, B> {
    /// Keeps strings of up to `cap` bytes, not a link's length: a page's
    /// text is longer than any link.
    pub(super) fn keeping(mut self, cap: usize) -> Self {
        self.cap = cap;
        self
    }

    fn keep(&self, text: &mut Vec<u8>, byte: u8) {
        if text.len() <= self.cap {
            text.push(byte);
        }
    }

    pub(super) fn name(&mut self) -> Result<Token, PdfError> {
        self.bump()?;
        let raw = self.word()?;
        let mut name = Vec::with_capacity(raw.len());
        let mut at = 0;
        while let Some(&byte) = raw.get(at) {
            let escaped = (byte == b'#')
                .then(|| Some(hex(*raw.get(at + 1)?)? << 4 | hex(*raw.get(at + 2)?)?))
                .flatten();
            match escaped {
                Some(byte) => {
                    name.push(byte);
                    at += 3;
                }
                None => {
                    name.push(byte);
                    at += 1;
                }
            }
        }
        if name.len() > MAX_NAME {
            return Err(PdfError::Malformed);
        }
        Ok(Token::Name(name))
    }

    pub(super) fn literal(&mut self) -> Result<Token, PdfError> {
        self.bump()?;
        let mut text = Vec::new();
        let mut depth = 1u32;
        loop {
            let byte = self.bump()?.ok_or(PdfError::Malformed)?;
            match byte {
                b'(' => {
                    depth += 1;
                    self.keep(&mut text, byte);
                }
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(Token::Str(text));
                    }
                    self.keep(&mut text, byte);
                }
                b'\\' => self.escape(&mut text)?,
                _ => self.keep(&mut text, byte),
            }
        }
    }

    fn escape(&mut self, text: &mut Vec<u8>) -> Result<(), PdfError> {
        let byte = self.bump()?.ok_or(PdfError::Malformed)?;
        let plain = match byte {
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'b' => 0x08,
            b'f' => 0x0c,
            b'\r' => {
                if self.peek()? == Some(b'\n') {
                    self.bump()?;
                }
                return Ok(());
            }
            b'\n' => return Ok(()),
            b'0'..=b'7' => {
                let mut value = u32::from(byte - b'0');
                for _ in 0..2 {
                    match self.peek()? {
                        Some(digit @ b'0'..=b'7') => {
                            self.bump()?;
                            value = value * 8 + u32::from(digit - b'0');
                        }
                        _ => break,
                    }
                }
                (value & 0xff) as u8
            }
            other => other,
        };
        self.keep(text, plain);
        Ok(())
    }

    pub(super) fn hex_string(&mut self) -> Result<Token, PdfError> {
        let mut text = Vec::new();
        let mut high: Option<u8> = None;
        loop {
            let byte = self.bump()?.ok_or(PdfError::Malformed)?;
            if byte == b'>' {
                if let Some(high) = high {
                    self.keep(&mut text, high << 4);
                }
                return Ok(Token::Str(text));
            }
            let Some(digit) = hex(byte) else {
                if is_space(byte) {
                    continue;
                }
                return Err(PdfError::Malformed);
            };
            match high.take() {
                Some(high) => self.keep(&mut text, high << 4 | digit),
                None => high = Some(digit),
            }
        }
    }
}

/// A number token, or `None` for a word. A real keeps its value, which a
/// rectangle needs; a malformed one such as `.` reads as zero.
pub(super) fn number(word: &[u8]) -> Option<Token> {
    let first = *word.first()?;
    if !(first.is_ascii_digit() || matches!(first, b'+' | b'-' | b'.')) {
        return None;
    }
    let text = std::str::from_utf8(word).ok()?;
    if let Ok(value) = text.parse::<i64>() {
        return Some(Token::Int(value));
    }
    let digits = text.trim_start_matches(['+', '-']);
    let numeric = !digits.is_empty()
        && digits
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.')
        && digits.bytes().filter(|byte| *byte == b'.').count() <= 1;
    if !numeric {
        return None;
    }
    let magnitude = digits.parse::<f64>().unwrap_or(0.0);
    Some(Token::Real(if text.starts_with('-') {
        -magnitude
    } else {
        magnitude
    }))
}
