//! A content stream's tokens and operands, read for text: a string keeps
//! up to [`MAX_OPERAND_TEXT`] bytes, not a link's length, across all of an
//! array's strings, and any cut is reported; an array counts every item
//! toward [`MAX_ITEMS`]; an inline dictionary is passed over without being
//! held (docs/guidelines/agents.md A12; docs/guidelines/text.md T6;
//! docs/guidelines/envelopes.md E10).

use super::super::lexer::{Budget, Bytes, Lexer, MAX_ITEMS, Mem, Obj, Token};
use super::super::{MAX_DEPTH, PdfError};
use super::MAX_PAGE_TEXT;

/// A text operand keeps at most this many bytes, across all of a `TJ`
/// array's strings; the rest is cut and the page marked.
pub(super) const MAX_OPERAND_TEXT: usize = 4 * MAX_PAGE_TEXT;

/// The next token at `at`, none at the end of the stream.
pub(super) fn next(budget: &Budget, data: &[u8], at: &mut u64) -> Result<Option<Token>, PdfError> {
    let mut bytes = Mem(data);
    let mut lexer = Lexer::new(&mut bytes, *at, budget).keeping(MAX_OPERAND_TEXT);
    let token = lexer.token()?;
    *at = lexer.pos;
    Ok((token != Token::End).then_some(token))
}

/// An operand: a number, string or name as it is, an array's numbers and
/// strings, and nothing kept of an inline dictionary. None when an array
/// holds more than [`MAX_ITEMS`] items of any kind; `clipped` is set when
/// text was cut.
pub(super) fn operand(
    budget: &Budget,
    data: &[u8],
    at: &mut u64,
    token: Token,
    clipped: &mut bool,
) -> Result<Option<Obj>, PdfError> {
    let mut bytes = Mem(data);
    let mut lexer = Lexer::new(&mut bytes, *at, budget);
    let mut held = 0;
    let value = match token {
        Token::Int(value) => Obj::Int(value),
        Token::Real(value) => Obj::Real(value),
        Token::Str(text) => clip(text, &mut held, clipped),
        Token::Name(name) => Obj::Name(name),
        Token::DictOpen => {
            skip_dict(&mut lexer)?;
            Obj::Null
        }
        Token::ArrayOpen => {
            let mut items = Vec::new();
            loop {
                // A string keeps no more than the array may still hold,
                // and one byte to see that it was longer.
                lexer.cap = MAX_OPERAND_TEXT - held;
                let item = match lexer.token()? {
                    Token::ArrayClose => break,
                    Token::End => return Err(PdfError::Malformed),
                    _ if items.len() == MAX_ITEMS => return Ok(None),
                    Token::Int(value) => Obj::Int(value),
                    Token::Real(value) => Obj::Real(value),
                    Token::Str(text) => clip(text, &mut held, clipped),
                    _ => Obj::Null,
                };
                items.push(item);
            }
            Obj::Array(items)
        }
        _ => Obj::Null,
    };
    *at = lexer.pos;
    Ok(Some(value))
}

/// `text` cut to what an operand may still hold, marking any cut; nothing
/// when nothing of it fits.
fn clip(mut text: Vec<u8>, held: &mut usize, clipped: &mut bool) -> Obj {
    let room = MAX_OPERAND_TEXT - *held;
    if text.len() > room {
        *clipped = true;
        if room == 0 {
            return Obj::Null;
        }
        text.truncate(room);
        text.shrink_to_fit();
    }
    *held += text.len();
    Obj::Str(text)
}

/// Past an inline dictionary, from just after its `<<`, nothing held.
fn skip_dict<B: Bytes + ?Sized>(lexer: &mut Lexer<'_, B>) -> Result<(), PdfError> {
    let mut depth = 1usize;
    while depth > 0 {
        match lexer.token()? {
            Token::DictOpen if depth == MAX_DEPTH => return Err(PdfError::Malformed),
            Token::DictOpen => depth += 1,
            Token::DictClose => depth -= 1,
            Token::End => return Err(PdfError::Malformed),
            _ => {}
        }
    }
    Ok(())
}

pub(super) fn number(value: &Obj) -> Option<f64> {
    match value {
        Obj::Int(value) => Some(*value as f64),
        Obj::Real(value) => Some(*value),
        _ => None,
    }
}
