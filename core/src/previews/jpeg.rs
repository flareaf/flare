//! The one image a link preview may carry: a small 8-bit Huffman JPEG whose
//! structure is checked whole, tables and scans included, without decoding
//! a pixel, with every APP and comment segment removed and nothing after
//! its end (docs/guidelines/release.md R9; docs/guidelines/envelopes.md
//! E11). Anything else gives a text-only card.

/// A complete baseline or progressive 8-bit Huffman JPEG of at most `side`
/// pixels each way: quantization and Huffman tables that hold exactly what
/// they declare, a frame whose components use defined tables, scans that
/// name the frame's components and carry entropy-coded data, and the end
/// marker last. Its metadata segments are dropped from the copy returned.
pub(crate) fn scrubbed_jpeg(bytes: &[u8], side: u16) -> Option<Vec<u8>> {
    if !bytes.starts_with(&[0xff, 0xd8]) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len());
    out.extend_from_slice(&[0xff, 0xd8]);
    let mut at = 2;
    let mut frame: Option<Vec<(u8, u8)>> = None;
    let (mut quant, mut dc, mut ac) = ([false; 4], [false; 4], [false; 4]);
    let mut scanned = false;
    loop {
        if bytes.get(at) != Some(&0xff) {
            return None;
        }
        while bytes.get(at) == Some(&0xff) {
            at += 1;
        }
        let code = *bytes.get(at)?;
        at += 1;
        if code == 0xd9 {
            if !scanned || at != bytes.len() {
                return None;
            }
            out.extend_from_slice(&[0xff, 0xd9]);
            return Some(out);
        }
        let header = bytes.get(at..at + 2)?;
        let len = usize::from(u16::from_be_bytes([header[0], header[1]]));
        let end = at
            .checked_add(len)
            .filter(|end| len >= 2 && *end <= bytes.len())?;
        let payload = &bytes[at + 2..end];
        let keep = match code {
            0xc0 | 0xc2 if frame.is_none() => {
                frame = Some(frame_components(payload, side, &quant)?);
                true
            }
            0xdb => quantization(payload, &mut quant),
            0xc4 => huffman(payload, &mut dc, &mut ac),
            0xdd => payload.len() == 2,
            0xda => {
                scan(payload, frame.as_deref()?, &dc, &ac)?;
                true
            }
            0xe0..=0xef | 0xfe => false,
            _ => return None,
        };
        if !keep && !matches!(code, 0xe0..=0xef | 0xfe) {
            return None;
        }
        if keep {
            out.extend_from_slice(&[0xff, code]);
            out.extend_from_slice(&bytes[at..end]);
        }
        at = end;
        if code == 0xda {
            // Entropy-coded data runs to the next marker that is not a
            // stuffed byte or a restart, and must not be empty.
            let start = at;
            let mut cursor = at;
            let mut has_data = false;
            loop {
                let next = cursor + bytes.get(cursor..)?.iter().position(|b| *b == 0xff)?;
                has_data |= next > cursor;
                match bytes.get(next + 1)? {
                    0x00 => {
                        has_data = true;
                        cursor = next + 2;
                    }
                    0xd0..=0xd7 => cursor = next + 2,
                    _ => {
                        if !has_data {
                            return None;
                        }
                        out.extend_from_slice(&bytes[start..next]);
                        at = next;
                        break;
                    }
                }
            }
            scanned = true;
        }
    }
}

/// An 8-bit frame of 1 or 3 components within `side`, each with sampling
/// factors 1–4 and an already defined quantization table: its component
/// ids and table numbers.
fn frame_components(payload: &[u8], side: u16, quant: &[bool; 4]) -> Option<Vec<(u8, u8)>> {
    let (&[8, y_hi, y_lo, x_hi, x_lo, n], rest) = payload.split_first_chunk::<6>()? else {
        return None;
    };
    let (height, width) = (
        u16::from_be_bytes([y_hi, y_lo]),
        u16::from_be_bytes([x_hi, x_lo]),
    );
    if !(1..=side).contains(&height)
        || !(1..=side).contains(&width)
        || !matches!(n, 1 | 3)
        || rest.len() != usize::from(n) * 3
    {
        return None;
    }
    rest.chunks_exact(3)
        .map(|component| {
            let (id, sampling, table) = (component[0], component[1], component[2]);
            let good = (1..=4).contains(&(sampling >> 4))
                && (1..=4).contains(&(sampling & 0x0f))
                && usize::from(table) < 4
                && quant[usize::from(table)];
            good.then_some((id, table))
        })
        .collect()
}

/// 8-bit quantization tables, exactly 65 bytes each.
fn quantization(payload: &[u8], quant: &mut [bool; 4]) -> bool {
    if payload.is_empty() || !payload.len().is_multiple_of(65) {
        return false;
    }
    payload.chunks_exact(65).all(|table| {
        let (precision, id) = (table[0] >> 4, usize::from(table[0] & 0x0f));
        let good = precision == 0 && id < 4;
        if good {
            quant[id] = true;
        }
        good
    })
}

/// Huffman tables whose sixteen counts name exactly the symbols that follow
/// and fit a prefix code.
fn huffman(payload: &[u8], dc: &mut [bool; 4], ac: &mut [bool; 4]) -> bool {
    let mut rest = payload;
    if rest.is_empty() {
        return false;
    }
    while !rest.is_empty() {
        let Some((&class_id, after)) = rest.split_first() else {
            return false;
        };
        let (class, id) = (class_id >> 4, usize::from(class_id & 0x0f));
        let Some((counts, after)) = after.split_first_chunk::<16>() else {
            return false;
        };
        let symbols: usize = counts.iter().map(|count| usize::from(*count)).sum();
        if class > 1
            || id >= 4
            || symbols == 0
            || symbols > 256
            || after.len() < symbols
            || !prefix_code(counts)
        {
            return false;
        }
        if class == 0 {
            dc[id] = true;
        } else {
            ac[id] = true;
        }
        rest = &after[symbols..];
    }
    true
}

/// Whether codes of these lengths (1 to 16 bits) fit a prefix code with
/// the all-ones code of each length left unused, as JPEG decoders require:
/// at each length fewer codes than the space the shorter ones leave.
pub(super) fn prefix_code(counts: &[u8; 16]) -> bool {
    let mut free: u32 = 2;
    for count in counts {
        let count = u32::from(*count);
        if count >= free {
            return false;
        }
        free = (free - count) * 2;
    }
    true
}

/// A scan naming distinct frame components with defined Huffman tables and
/// a valid spectral and approximation range.
fn scan(payload: &[u8], frame: &[(u8, u8)], dc: &[bool; 4], ac: &[bool; 4]) -> Option<()> {
    let (&n, rest) = payload.split_first()?;
    if n == 0 || usize::from(n) > frame.len() || rest.len() != usize::from(n) * 2 + 3 {
        return None;
    }
    let (selectors, tail) = rest.split_at(usize::from(n) * 2);
    let (start, finish) = (tail[0], tail[1]);
    if start > 63 || finish > 63 || start > finish || tail[2] >> 4 > 13 || tail[2] & 0x0f > 13 {
        return None;
    }
    let mut seen = Vec::with_capacity(selectors.len() / 2);
    for selector in selectors.chunks_exact(2) {
        let (id, tables) = (selector[0], selector[1]);
        let (dc_table, ac_table) = (usize::from(tables >> 4), usize::from(tables & 0x0f));
        if seen.contains(&id)
            || !frame.iter().any(|(component, _)| *component == id)
            || dc_table >= 4
            || ac_table >= 4
            || (start == 0 && tail[2] >> 4 == 0 && !dc[dc_table])
            || (finish > 0 && !ac[ac_table])
        {
            return None;
        }
        seen.push(id);
    }
    Some(())
}
