//! A stream's filters: Flate through `miniz_oxide` in steps of at most
//! 64 KiB in and 1 MiB out, each counted against the call's decoded bytes,
//! its fuel and its clock before the next, and the PNG predictors in
//! place over whole rows only (docs/guidelines/envelopes.md E10;
//! docs/guidelines/text.md T6).

use miniz_oxide::inflate::TINFLStatus;
use miniz_oxide::inflate::stream::{InflateState, inflate as inflate_piece};
use miniz_oxide::{DataFormat, MZFlush, MZStatus};

use super::PdfError;
use super::lexer::{Budget, Dict, Obj};

/// Flate output is produced at most this many bytes at a time.
const PIECE: usize = 1024 * 1024;
/// Flate input is given at most this many bytes at a time.
const WINDOW: usize = 64 * 1024;

/// The stream's filters, Flate and its PNG predictors only.
pub(super) fn decode(dict: &Dict, raw: Vec<u8>, budget: &Budget) -> Result<Vec<u8>, PdfError> {
    let filters: Vec<&[u8]> = match dict.get(b"Filter") {
        None | Some(Obj::Null) => Vec::new(),
        Some(Obj::Name(name)) => vec![name],
        Some(Obj::Array(items)) => items
            .iter()
            .map(|item| item.name().ok_or(PdfError::Malformed))
            .collect::<Result<_, _>>()?,
        Some(_) => return Err(PdfError::Malformed),
    };
    let params = |index: usize| match dict.get(b"DecodeParms") {
        Some(Obj::Dict(params)) if index == 0 => Some(params),
        Some(Obj::Array(items)) => match items.get(index) {
            Some(Obj::Dict(params)) => Some(params),
            _ => None,
        },
        _ => None,
    };
    let mut data = raw;
    for (index, filter) in filters.into_iter().enumerate() {
        if !matches!(filter, b"FlateDecode" | b"Fl") {
            return Err(PdfError::Malformed);
        }
        data = inflate(&data, budget)?;
        if let Some(params) = params(index) {
            data = predict(params, data, budget)?;
        }
    }
    Ok(data)
}

/// Inflates `data` a piece at a time: at most [`WINDOW`] bytes of input
/// and [`PIECE`] of output per step, never more than the stream's cap or
/// the call's remaining allowance allocated, and the fuel and the clock
/// spent on both after every step. A missing checksum or a cut stream
/// keeps what it inflated.
pub(super) fn inflate(data: &[u8], budget: &Budget) -> Result<Vec<u8>, PdfError> {
    let mut state = InflateState::new_boxed(DataFormat::Zlib);
    let mut out = Vec::new();
    let mut input = data;
    loop {
        let room = budget.room(out.len());
        let start = out.len();
        let piece = PIECE.min(room.saturating_add(1));
        // Grown by doubling, never past what the stream may still hold.
        let want = start + piece;
        if out.capacity() < want {
            let grown = out
                .capacity()
                .saturating_mul(2)
                .max(want)
                .min(start + room + 1);
            out.reserve_exact(grown - start);
        }
        out.resize(want, 0);
        let window = input.get(..WINDOW).unwrap_or(input);
        let result = inflate_piece(
            &mut state,
            window,
            out.get_mut(start..).ok_or(PdfError::Malformed)?,
            MZFlush::None,
        );
        let (read, written) = (result.bytes_consumed, result.bytes_written);
        out.truncate(start + written);
        if written > room {
            return Err(PdfError::TooLarge);
        }
        budget.hold(written)?;
        budget.spend(((read + written) / 64) as u64 + 1)?;
        input = input.get(read..).unwrap_or_default();
        match result.status {
            Ok(MZStatus::StreamEnd) => return Ok(out),
            Ok(_) if written == 0 && read == 0 => return Ok(out),
            Ok(_) => {}
            Err(_) => {
                return match state.last_status() {
                    TINFLStatus::Adler32Mismatch
                    | TINFLStatus::NeedsMoreInput
                    | TINFLStatus::FailedCannotMakeProgress => Ok(out),
                    _ => Err(PdfError::Malformed),
                };
            }
        }
    }
}

/// Undoes a PNG predictor (10 to 15) in place, a row at a time, spending
/// fuel on each; 1 or absent is none. A row shorter than the columns name
/// is malformed, never padded.
pub(super) fn predict(
    params: &Dict,
    mut data: Vec<u8>,
    budget: &Budget,
) -> Result<Vec<u8>, PdfError> {
    let predictor = params.int(b"Predictor").unwrap_or(1);
    if predictor <= 1 {
        return Ok(data);
    }
    if predictor < 10 {
        return Err(PdfError::Malformed);
    }
    let columns = params.int(b"Columns").unwrap_or(1);
    let colors = params.int(b"Colors").unwrap_or(1);
    let bits = params.int(b"BitsPerComponent").unwrap_or(8);
    if !(1..=65_536).contains(&columns)
        || !(1..=32).contains(&colors)
        || ![1, 2, 4, 8, 16].contains(&bits)
    {
        return Err(PdfError::Malformed);
    }
    let pixel = ((colors * bits + 7) / 8) as usize;
    let row = ((columns * colors * bits + 7) / 8) as usize;
    if !data.len().is_multiple_of(row + 1) {
        return Err(PdfError::Malformed);
    }
    let rows = data.len() / (row + 1);
    // Row `n` is read from `n * (row + 1) + 1` and written to `n * row`,
    // never ahead of what is still to be read; the row above is the one
    // just written.
    for line in 0..rows {
        budget.spend(row as u64 / 64 + 1)?;
        let (from, to) = (line * (row + 1), line * row);
        let kind = data[from];
        for at in 0..row {
            let raw = data[from + 1 + at];
            let left = if at >= pixel {
                data[to + at - pixel]
            } else {
                0
            };
            let up = if line > 0 { data[to - row + at] } else { 0 };
            let corner = if line > 0 && at >= pixel {
                data[to - row + at - pixel]
            } else {
                0
            };
            data[to + at] = raw.wrapping_add(match kind {
                0 => 0,
                1 => left,
                2 => up,
                3 => ((u16::from(left) + u16::from(up)) / 2) as u8,
                4 => paeth(left, up, corner),
                _ => return Err(PdfError::Malformed),
            });
        }
    }
    data.truncate(rows * row);
    Ok(data)
}

fn paeth(left: u8, up: u8, corner: u8) -> u8 {
    let estimate = i16::from(left) + i16::from(up) - i16::from(corner);
    let (a, b, c) = (
        (estimate - i16::from(left)).abs(),
        (estimate - i16::from(up)).abs(),
        (estimate - i16::from(corner)).abs(),
    );
    if a <= b && a <= c {
        left
    } else if b <= c {
        up
    } else {
        corner
    }
}
