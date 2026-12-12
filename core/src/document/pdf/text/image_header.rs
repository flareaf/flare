//! An inline image's dictionary, read only for where its data ends: the
//! fields that find the end are kept, as small values, and every other
//! value is passed over without being built, nested at most
//! [`MAX_NESTING`] deep and [`MAX_TOKENS`] tokens long. A field named
//! twice, by its short or its full name, with two values cannot be
//! trusted to find the end (docs/guidelines/agents.md A12;
//! docs/guidelines/envelopes.md E10; docs/guidelines/text.md T6).
//!
//! `/DecodeParms` changes no filter's encoded length, so it is passed over
//! with the rest.

use super::super::PdfError;
use super::super::lexer::{Bytes, Lexer, Token};

/// An inline image's dictionary holds at most this many entries.
const MAX_ENTRIES: usize = 64;
/// A value nests arrays and dictionaries at most this deep.
const MAX_NESTING: usize = 8;
/// A value is at most this many tokens long.
const MAX_TOKENS: usize = 1024;

/// The fields that find where an image's data ends.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Field {
    Width,
    Height,
    Bits,
    Space,
    Filter,
    Mask,
    Length,
}

/// A field's value, as much of it as finds the end.
#[derive(Clone, PartialEq, Debug)]
pub(super) enum Value {
    Int(i64),
    Name(Vec<u8>),
    Bool(bool),
    /// An empty array.
    Empty,
    /// An array, by its first item when that is a name.
    List(Option<Vec<u8>>),
    Other,
}

/// The fields an inline image's dictionary gives, each once.
#[derive(Default, Debug)]
pub(super) struct Header(Vec<(Field, Value)>);

impl Header {
    pub(super) fn get(&self, field: Field) -> Option<&Value> {
        self.0
            .iter()
            .find(|(seen, _)| *seen == field)
            .map(|(_, value)| value)
    }
}

fn field(key: &[u8]) -> Option<Field> {
    Some(match key {
        b"W" | b"Width" => Field::Width,
        b"H" | b"Height" => Field::Height,
        b"BPC" | b"BitsPerComponent" => Field::Bits,
        b"CS" | b"ColorSpace" => Field::Space,
        b"F" | b"Filter" => Field::Filter,
        b"IM" | b"ImageMask" => Field::Mask,
        b"L" | b"Length" => Field::Length,
        _ => return None,
    })
}

/// The dictionary from just after `BI` to just past `ID`. None when it
/// cannot be trusted to find the data's end: the stream ends first, it
/// holds too many entries, a value nests or runs past the caps, or a field
/// has two values.
pub(super) fn header<B: Bytes + ?Sized>(
    lexer: &mut Lexer<'_, B>,
) -> Result<Option<Header>, PdfError> {
    let mut header = Header::default();
    for _ in 0..=MAX_ENTRIES {
        let key = match lexer.token()? {
            Token::Word(word) if word == b"ID" => return Ok(Some(header)),
            Token::Name(key) => key,
            Token::End => return Ok(None),
            _ => return Err(PdfError::Malformed),
        };
        let Some(value) = value(lexer)? else {
            return Ok(None);
        };
        let Some(field) = field(&key) else {
            continue;
        };
        match header.get(field) {
            Some(seen) if *seen != value => return Ok(None),
            Some(_) => {}
            None => header.0.push((field, value)),
        }
    }
    Ok(None)
}

/// One value: a number, name or boolean as it is, an array by its first
/// name, anything else passed over. None past the caps.
fn value<B: Bytes + ?Sized>(lexer: &mut Lexer<'_, B>) -> Result<Option<Value>, PdfError> {
    let token = lexer.token()?;
    let array = token == Token::ArrayOpen;
    Ok(Some(match token {
        Token::Int(value) => Value::Int(value),
        Token::Name(name) => Value::Name(name),
        Token::Real(_) | Token::Str(_) => Value::Other,
        Token::Word(word) => match word.as_slice() {
            b"true" => Value::Bool(true),
            b"false" => Value::Bool(false),
            b"null" => Value::Other,
            _ => return Err(PdfError::Malformed),
        },
        Token::ArrayOpen | Token::DictOpen => {
            // Open containers, innermost last: true for an array.
            let mut open = vec![array];
            let mut first = None;
            let mut tokens = 0;
            while let Some(&inner) = open.last() {
                let next = lexer.token()?;
                tokens += 1;
                if tokens > MAX_TOKENS {
                    return Ok(None);
                }
                if array && tokens == 1 {
                    first = match &next {
                        Token::ArrayClose => Some(Value::Empty),
                        Token::Name(name) => Some(Value::List(Some(name.clone()))),
                        _ => Some(Value::List(None)),
                    };
                }
                match next {
                    Token::ArrayOpen | Token::DictOpen if open.len() == MAX_NESTING => {
                        return Ok(None);
                    }
                    Token::ArrayOpen => open.push(true),
                    Token::DictOpen => open.push(false),
                    Token::ArrayClose if inner => {
                        open.pop();
                    }
                    Token::DictClose if !inner => {
                        open.pop();
                    }
                    Token::ArrayClose | Token::DictClose | Token::End => {
                        return Err(PdfError::Malformed);
                    }
                    _ => {}
                }
            }
            first.unwrap_or(Value::Other)
        }
        Token::ArrayClose | Token::DictClose | Token::End => return Err(PdfError::Malformed),
    }))
}
