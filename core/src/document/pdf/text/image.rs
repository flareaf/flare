//! An inline image skipped at its real end: the length its dimensions
//! give, or the end its first filter marks for ASCIIHex, ASCII85,
//! RunLength, Flate and DCT data, then `EI`. A declared `/L` or `/Length`
//! only checks that end, never sets it. An image whose end cannot be
//! known, whose length disagrees, or whose dictionary cannot be trusted
//! (see `image_header`) stops the page there, so its bytes are never read
//! as operators, as PDF.js reads them by filter
//! (docs/guidelines/agents.md A12; docs/guidelines/envelopes.md E10;
//! docs/guidelines/text.md T6).
//!
//! Flate data is inflated to find its end, each piece counted against the
//! call's decoded bytes and one stream's cap like any stream's.

use miniz_oxide::inflate::stream::{InflateState, inflate};
use miniz_oxide::{DataFormat, MZFlush, MZStatus};

use super::super::PdfError;
use super::super::lexer::{Budget, Lexer, Mem, is_space};
use super::super::reader::Doc;
use super::image_header::{Field, Header, Value, header};

/// Flate data is inflated this many bytes at a time to find its end.
const PIECE: usize = 64 * 1024;

/// Past an inline image, from just after `BI`: false when its end cannot
/// be known, or the stream ends first.
pub(super) fn skip_image(doc: &Doc<'_>, data: &[u8], at: &mut u64) -> Result<bool, PdfError> {
    let mut bytes = Mem(data);
    let mut lexer = Lexer::new(&mut bytes, *at, &doc.budget);
    let Some(header) = header(&mut lexer)? else {
        return Ok(false);
    };
    // One white-space byte ends `ID`; the data follows it.
    let pos = usize::try_from(lexer.pos).map_err(|_| PdfError::Malformed)?;
    let start = pos + usize::from(data.get(pos).copied().is_some_and(is_space));
    let Some(end) = data_end(&doc.budget, &header, data, start)? else {
        return Ok(false);
    };
    let rest = data.get(end..).unwrap_or_default();
    let blank = rest.iter().take_while(|byte| is_space(**byte)).count();
    doc.budget.spend(blank as u64 / 64 + 1)?;
    let ei = end + blank;
    let after = data.get(ei + 2).copied();
    if data.get(ei..ei + 2) != Some(b"EI") || !after.is_none_or(ends_word) {
        return Ok(false);
    }
    *at = (ei + 2) as u64;
    Ok(true)
}

fn ends_word(byte: u8) -> bool {
    is_space(byte) || b"()<>[]{}/%".contains(&byte)
}

/// A field as a size: a whole number, not negative.
fn size(header: &Header, field: Field) -> Option<usize> {
    match header.get(field)? {
        Value::Int(value) => usize::try_from(*value).ok(),
        _ => None,
    }
}

/// Where the image data that starts at `start` ends, if that is known and
/// agrees with any length the image declares.
fn data_end(
    budget: &Budget,
    header: &Header,
    data: &[u8],
    start: usize,
) -> Result<Option<usize>, PdfError> {
    let rest = data.get(start..).unwrap_or_default();
    let filter = match header.get(Field::Filter) {
        None | Some(Value::Empty) => None,
        Some(Value::Name(name) | Value::List(Some(name))) => Some(name.as_slice()),
        Some(_) => return Ok(None),
    };
    let found = match filter {
        None => raw_len(header).filter(|len| *len <= rest.len()),
        Some(b"AHx" | b"ASCIIHexDecode") => rest.iter().position(|b| *b == b'>').map(|i| i + 1),
        Some(b"A85" | b"ASCII85Decode") => rest.windows(2).position(|p| p == b"~>").map(|i| i + 2),
        Some(b"RL" | b"RunLengthDecode") => run_length_end(rest),
        Some(b"Fl" | b"FlateDecode") => flate_end(budget, rest)?,
        Some(b"DCT" | b"DCTDecode") => jpeg_end(rest),
        Some(_) => None,
    };
    budget.spend(found.unwrap_or(rest.len()) as u64 / 64 + 1)?;
    let declared = header
        .get(Field::Length)
        .map(|_| size(header, Field::Length));
    Ok(match (found, declared) {
        (Some(len), None) => Some(start + len),
        (Some(len), Some(Some(declared))) if declared == len => Some(start + len),
        _ => None,
    })
}

/// Unfiltered data's length: its rows of width × components × bits,
/// each padded to a byte, times its height. None for a colour space
/// named in the resources, whose components are not known here.
fn raw_len(header: &Header) -> Option<usize> {
    let (width, height) = (size(header, Field::Width)?, size(header, Field::Height)?);
    let mask = header.get(Field::Mask) == Some(&Value::Bool(true));
    let (bits, parts) = if mask {
        (1, 1)
    } else {
        let bits = size(header, Field::Bits).filter(|b| [1, 2, 4, 8, 16].contains(b))?;
        let parts = match header.get(Field::Space)? {
            Value::Name(name) => match name.as_slice() {
                b"G" | b"DeviceGray" | b"CalGray" => 1,
                b"RGB" | b"DeviceRGB" | b"CalRGB" => 3,
                b"CMYK" | b"DeviceCMYK" => 4,
                _ => return None,
            },
            Value::List(Some(name)) if matches!(name.as_slice(), b"I" | b"Indexed") => 1,
            _ => return None,
        };
        (bits, parts)
    };
    let row = width
        .checked_mul(parts)?
        .checked_mul(bits)?
        .checked_add(7)?
        / 8;
    row.checked_mul(height)
}

/// RunLength data ends at its end-of-data byte, 128.
fn run_length_end(rest: &[u8]) -> Option<usize> {
    let mut at = 0;
    while let Some(&length) = rest.get(at) {
        at += match length {
            128 => return Some(at + 1),
            0..=127 => usize::from(length) + 2,
            _ => 2,
        };
    }
    None
}

/// Flate data ends where its zlib stream does: inflated to find it, every
/// piece, the last too, held against the call's decoded bytes and one
/// stream's cap before it counts, and spending fuel.
fn flate_end(budget: &Budget, rest: &[u8]) -> Result<Option<usize>, PdfError> {
    let mut state = InflateState::new_boxed(DataFormat::Zlib);
    let mut out = vec![0; PIECE];
    let (mut read, mut written) = (0usize, 0usize);
    loop {
        let room = budget.room(written);
        // One byte past the room shows that the data is larger.
        let piece = PIECE.min(room.saturating_add(1));
        let input = rest.get(read..).unwrap_or_default();
        let result = inflate(
            &mut state,
            input.get(..PIECE).unwrap_or(input),
            out.get_mut(..piece).ok_or(PdfError::Malformed)?,
            MZFlush::None,
        );
        let (took, gave) = (result.bytes_consumed, result.bytes_written);
        if gave > room {
            return Err(PdfError::TooLarge);
        }
        budget.hold(gave)?;
        budget.spend(((took + gave) / 64) as u64 + 1)?;
        read += took;
        written += gave;
        match result.status {
            Ok(MZStatus::StreamEnd) => return Ok(Some(read)),
            Ok(_) if took + gave > 0 => {}
            _ => return Ok(None),
        }
    }
}

/// DCT data ends at the JPEG's end-of-image marker, found by walking its
/// segments and, after each start of scan, its entropy-coded bytes.
fn jpeg_end(rest: &[u8]) -> Option<usize> {
    if !rest.starts_with(&[0xff, 0xd8]) {
        return None;
    }
    let mut at = 2;
    loop {
        if *rest.get(at)? != 0xff {
            return None;
        }
        while *rest.get(at)? == 0xff {
            at += 1;
        }
        let marker = *rest.get(at)?;
        at += 1;
        match marker {
            0xd9 => return Some(at),
            0x01 | 0xd0..=0xd8 => continue,
            _ => {}
        }
        let length = usize::from(u16::from_be_bytes([*rest.get(at)?, *rest.get(at + 1)?]));
        if length < 2 {
            return None;
        }
        at += length;
        if marker == 0xda {
            // A stuffed 0xFF 0x00, a restart or fill bytes stay inside the
            // scan; any other marker ends it.
            loop {
                if *rest.get(at)? != 0xff {
                    at += 1;
                    continue;
                }
                match *rest.get(at + 1)? {
                    0x00 | 0xd0..=0xd7 => at += 2,
                    0xff => at += 1,
                    _ => break,
                }
            }
        }
    }
}
