//! A `/ToUnicode` CMap: its code space and its mappings, each kept by code
//! width, so a code is read at the width its code space gives and looked
//! up only among the mappings of that width (docs/guidelines/agents.md
//! A12; docs/guidelines/text.md T2; docs/guidelines/envelopes.md E10).
//!
//! Every part is bounded: at most [`MAX_SPACE`] code-space ranges, merged
//! and searched by halves, and [`MAX_MAP_ENTRIES`] ranges and characters;
//! a code's lookup costs at most [`CMap::cost`] steps, which the caller
//! spends as fuel.

use std::collections::HashMap;

use super::super::PdfError;
use super::super::glyphs::{MAX_UNITS, glyph, utf16};
use super::super::lexer::{Budget, Lexer, Mem, Token};

/// A map keeps at most this many ranges and characters.
pub(super) const MAX_MAP_ENTRIES: usize = 10_000;
/// A map keeps at most this many code-space ranges; later ones are not read.
pub(super) const MAX_SPACE: usize = 256;
/// A `bfrange` array lists at most this many targets.
const MAX_LIST: usize = 256;
/// Overlapping ranges are rare: a code is looked for among this many
/// ranges of its width that start at or below it.
const LOOKBACK: usize = 8;

/// A CMap's code space, single codes and ranges.
#[derive(Default)]
pub(super) struct CMap {
    /// By code width less one: disjoint `(lo, hi)`, sorted.
    space: [Vec<(u32, u32)>; 4],
    chars: HashMap<(usize, u32), String>,
    /// By code width less one: `(lo, hi, target)`, sorted by `lo`.
    ranges: [Vec<(u32, u32, Target)>; 4],
    cost: u64,
}

enum Target {
    /// The first code's UTF-16 units; later codes add to the last unit.
    Offset(Vec<u16>),
    /// One string per code.
    List(Vec<String>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Space,
    Char,
    Range,
}

impl CMap {
    /// The steps one code's width and lookup take at most.
    pub(super) fn cost(&self) -> u64 {
        self.cost
    }

    /// The width of the code `rest` starts with: the narrowest its code
    /// space holds. None without a code space, or when no width fits.
    pub(super) fn code_len(&self, rest: &[u8]) -> Option<usize> {
        if self.space.iter().all(Vec::is_empty) {
            return None;
        }
        (1..=4).find(|len| {
            let (Some(code), Some(space)) = (rest.get(..*len), self.space.get(len - 1)) else {
                return false;
            };
            let value = number(code);
            let next = space.partition_point(|(lo, _)| *lo <= value);
            next > 0 && space.get(next - 1).is_some_and(|(_, hi)| value <= *hi)
        })
    }

    pub(super) fn get(&self, code: u32, len: usize) -> Option<String> {
        if let Some(text) = self.chars.get(&(len, code)) {
            return Some(text.clone());
        }
        let ranges = self.ranges.get(len.checked_sub(1)?)?;
        let next = ranges.partition_point(|(lo, _, _)| *lo <= code);
        let (lo, _, target) = ranges[..next]
            .iter()
            .rev()
            .take(LOOKBACK)
            .find(|(_, hi, _)| code <= *hi)?;
        let step = code - lo;
        match target {
            Target::Offset(units) => {
                let mut units = units.clone();
                let last = units.last_mut()?;
                *last = last.checked_add(u16::try_from(step).ok()?)?;
                Some(utf16(&units))
            }
            Target::List(list) => list.get(step as usize).cloned(),
        }
    }

    fn entries(&self) -> usize {
        self.chars.len() + self.ranges.iter().map(Vec::len).sum::<usize>()
    }

    /// Sorted and merged for search, with the cost of one code's lookup.
    fn finish(mut self) -> Self {
        for space in &mut self.space {
            space.sort_unstable();
            let mut merged: Vec<(u32, u32)> = Vec::with_capacity(space.len());
            for (lo, hi) in space.drain(..) {
                match merged.last_mut() {
                    Some(last) if lo <= last.1.saturating_add(1) => last.1 = last.1.max(hi),
                    _ => merged.push((lo, hi)),
                }
            }
            *space = merged;
        }
        for ranges in &mut self.ranges {
            ranges.sort_by_key(|(lo, _, _)| *lo);
        }
        let halves = |len: usize| u64::from(usize::BITS - len.leading_zeros());
        let space: u64 = self.space.iter().map(|space| halves(space.len())).sum();
        let ranges = self.ranges.iter().map(|r| halves(r.len())).max();
        self.cost = 2 + space + ranges.unwrap_or(0) + LOOKBACK as u64;
        self
    }
}

/// A CMap's mappings, as many as are well formed: a malformed part ends
/// the read with what came before it.
pub(super) fn cmap(budget: &Budget, data: &[u8]) -> Result<CMap, PdfError> {
    let mut map = CMap::default();
    let mut bytes = Mem(data);
    let mut lexer = Lexer::new(&mut bytes, 0, budget);
    let mut operands: Vec<Token> = Vec::new();
    let mut section = None;
    loop {
        if map.entries() >= MAX_MAP_ENTRIES {
            break;
        }
        let token = match lexer.token() {
            Ok(Token::End) | Err(PdfError::Malformed) => break,
            Ok(token) => token,
            Err(other) => return Err(other),
        };
        match token {
            Token::Word(word) => {
                section = match word.as_slice() {
                    b"begincodespacerange" => Some(Section::Space),
                    b"beginbfchar" => Some(Section::Char),
                    b"beginbfrange" => Some(Section::Range),
                    _ if word.starts_with(b"end") => None,
                    _ => section,
                };
                operands.clear();
            }
            Token::ArrayOpen if section == Some(Section::Range) => {
                let mut list = Vec::new();
                loop {
                    match lexer.token() {
                        Ok(Token::ArrayClose) => break,
                        Ok(Token::Str(units)) if list.len() < MAX_LIST => {
                            list.push(utf16(&units16(&units)));
                        }
                        Ok(Token::End) | Err(PdfError::Malformed) => return Ok(map.finish()),
                        Err(other) => return Err(other),
                        Ok(_) => {}
                    }
                }
                if let [Token::Str(lo), Token::Str(hi)] = operands.as_slice() {
                    push_range(&mut map, lo, hi, Target::List(list));
                }
                operands.clear();
            }
            token => {
                operands.push(token);
                if take(&mut map, section, &operands) || operands.len() >= 3 {
                    operands.clear();
                }
            }
        }
    }
    Ok(map.finish())
}

/// Records the operands when they make one entry of `section`.
fn take(map: &mut CMap, section: Option<Section>, operands: &[Token]) -> bool {
    match (section, operands) {
        (Some(Section::Space), [Token::Str(lo), Token::Str(hi)]) => {
            let kept: usize = map.space.iter().map(Vec::len).sum();
            if let (Some(lo), Some(hi)) = (code(lo), code(hi))
                && lo.0 == hi.0
                && lo.1 <= hi.1
                && kept < MAX_SPACE
                && let Some(space) = map.space.get_mut(lo.0 - 1)
            {
                space.push((lo.1, hi.1));
            }
            true
        }
        (Some(Section::Char), [Token::Str(src), dst]) => {
            let text = match dst {
                Token::Str(units) => Some(utf16(&units16(units))),
                Token::Name(name) => glyph(name),
                _ => None,
            };
            if let (Some(src), Some(text)) = (code(src), text) {
                map.chars.insert(src, text);
            }
            true
        }
        (Some(Section::Range), [Token::Str(lo), Token::Str(hi), Token::Str(dst)]) => {
            push_range(map, lo, hi, Target::Offset(units16(dst)));
            true
        }
        _ => false,
    }
}

fn push_range(map: &mut CMap, lo: &[u8], hi: &[u8], target: Target) {
    if let (Some(lo), Some(hi)) = (code(lo), code(hi))
        && lo.0 == hi.0
        && lo.1 <= hi.1
        && let Some(ranges) = map.ranges.get_mut(lo.0 - 1)
    {
        ranges.push((lo.1, hi.1, target));
    }
}

fn number(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0u32, |v, b| v << 8 | u32::from(*b))
}

/// A source code of one to four bytes: its width and value.
fn code(bytes: &[u8]) -> Option<(usize, u32)> {
    (1..=4)
        .contains(&bytes.len())
        .then(|| (bytes.len(), number(bytes)))
}

/// Big-endian UTF-16 units, at most [`MAX_UNITS`]; an odd last byte is
/// the high half of a unit.
fn units16(bytes: &[u8]) -> Vec<u16> {
    bytes
        .chunks(2)
        .take(MAX_UNITS)
        .map(|pair| u16::from_be_bytes([pair[0], pair.get(1).copied().unwrap_or(0)]))
        .collect()
}
