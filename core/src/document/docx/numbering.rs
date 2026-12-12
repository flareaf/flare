//! A DOCX's list numbering: abstract lists, their levels and the overrides
//! of each list, counted as the document reads so an item shows the
//! marker it is printed with, `3.(b)` or `iv.` (docs/guidelines/text.md
//! T7; docs/guidelines/envelopes.md E1–E3; docs/guidelines/delivery.md
//! D11–D13).
//!
//! At most [`MAX_NUMS`] lists and as many abstract lists, levels 0 to 8,
//! a `numStyleLink` chain of at most [`MAX_LINKS`], and a marker of at most
//! [`MAX_MARKER_BYTES`].

use std::collections::HashMap;

use super::package::{MAX_SMALL_PART, Package, PartKind};
use super::styles::{Styles, reference};
use super::xml::{Ns, Tag, Xml};
use super::zip::{Count, Zip};
use super::{Budget, DocxError};
use crate::text::clean_label;

/// At most this many lists, and as many abstract lists.
pub const MAX_NUMS: usize = 1024;
/// A `numStyleLink` chain is at most this long.
pub const MAX_LINKS: usize = 4;
/// A marker is at most this many bytes.
pub const MAX_MARKER_BYTES: usize = 32;
/// A level's `lvlText` template is kept to at most this many bytes.
pub const MAX_TEMPLATE_BYTES: usize = 128;
const LEVELS: usize = 9;

#[derive(Clone, Debug, Default)]
struct Level {
    start: u32,
    format: String,
    text: String,
    /// `w:lvlRestart`, one-based: an item at a level before it restarts
    /// this one; 0 never; absent, the level just before.
    restart: Option<usize>,
}

#[derive(Clone, Debug, Default)]
struct Abstract {
    levels: [Option<Level>; LEVELS],
    style_link: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct Num {
    abstract_id: u32,
    starts: [Option<u32>; LEVELS],
    levels: [Option<Level>; LEVELS],
}

/// What one list item is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Item {
    pub ordered: bool,
    pub marker: Option<String>,
}

#[derive(Default)]
pub(super) struct Numbering {
    abstracts: HashMap<u32, Abstract>,
    nums: HashMap<u32, Num>,
    /// Each list's counters, by level, as the document reads.
    counters: HashMap<u32, [Option<u32>; LEVELS]>,
    /// Each list's abstract list through its `numStyleLink`s, resolved
    /// the first time the list is used.
    targets: HashMap<u32, Option<u32>>,
}

impl Numbering {
    pub fn read(zip: &mut Zip<'_>, package: &Package, budget: &Budget) -> Result<Self, DocxError> {
        let mut out = Self::default();
        let Some(name) = package.part_of(PartKind::Numbering) else {
            return Ok(out);
        };
        let Some(part) = zip.part(name, MAX_SMALL_PART, Count::Text)? else {
            return Ok(out);
        };
        let mut xml = Xml::new(&part, budget)?;
        let root = xml.root()?;
        xml.children(&root, |xml, tag| {
            if out.abstracts.len() > MAX_NUMS || out.nums.len() > MAX_NUMS {
                return Err(DocxError::TooLarge);
            }
            let id = |name: &str| tag.w(name).and_then(|id| id.parse::<u32>().ok());
            if tag.is(Ns::W, "abstractNum")
                && let Some(id) = id("abstractNumId")
            {
                let parsed = abstract_num(xml, &tag)?;
                out.abstracts.entry(id).or_insert(parsed);
                return Ok(());
            }
            if tag.is(Ns::W, "num")
                && let Some(id) = id("numId")
            {
                let parsed = num(xml, &tag)?;
                out.nums.entry(id).or_insert(parsed);
                return Ok(());
            }
            xml.skip(&tag)
        })?;
        xml.end()?;
        Ok(out)
    }

    /// Counts the next item of list `num` at `level` and says how it is
    /// marked; `None` when the document defines no such list. Levels are
    /// read in place, never copied, and a marker stops growing at
    /// [`MAX_MARKER_BYTES`].
    pub fn next(
        &mut self,
        styles: &Styles,
        num: u32,
        level: u8,
    ) -> Result<Option<Item>, DocxError> {
        let level = usize::from(level).min(LEVELS - 1);
        if num == 0 {
            return Ok(None);
        }
        let Self {
            abstracts,
            nums,
            counters,
            targets,
        } = self;
        let Some(list) = nums.get(&num) else {
            return Ok(None);
        };
        let target = match targets.get(&num) {
            Some(target) => *target,
            None => {
                let target = target_of(abstracts, nums, styles, list.abstract_id)?;
                targets.insert(num, target);
                target
            }
        };
        let mut defs: [Option<(&Level, u32)>; LEVELS] = [None; LEVELS];
        for (at, slot) in defs.iter_mut().enumerate() {
            let def = list.levels[at].as_ref().or_else(|| {
                target
                    .and_then(|id| abstracts.get(&id))
                    .and_then(|found| found.levels[at].as_ref())
            });
            *slot = def.map(|def| (def, list.starts[at].unwrap_or(def.start)));
        }
        let Some((def, start)) = defs[level] else {
            return Ok(None);
        };
        let counters = counters.entry(num).or_default();
        counters[level] = Some(counters[level].map_or(start, |n| n.saturating_add(1)));
        // A deeper level restarts when this one comes before its
        // `lvlRestart` level (one-based), the level just before it unless it
        // says otherwise; 0 never restarts it.
        for (deeper, counter) in counters.iter_mut().enumerate().skip(level + 1) {
            let restart = defs[deeper]
                .and_then(|(def, _)| def.restart)
                .filter(|restart| *restart <= deeper)
                .unwrap_or(deeper);
            if level < restart {
                *counter = None;
            }
        }
        let format = def.format.as_str();
        let ordered = !matches!(format, "bullet" | "none");
        let marker = match format {
            "none" => None,
            "bullet" => Some(bullet(&def.text)),
            _ => {
                let mut text = String::with_capacity(2 * MAX_MARKER_BYTES);
                let mut chars = def.text.chars().peekable();
                while let Some(c) = chars.next() {
                    if text.len() >= MAX_MARKER_BYTES {
                        break;
                    }
                    let place = chars.peek().and_then(|d| d.to_digit(10));
                    match (c, place) {
                        ('%', Some(place @ 1..=9)) => {
                            chars.next();
                            let at = place as usize - 1;
                            let shown = defs[at];
                            let value = counters[at].or(shown.map(|(_, start)| start)).unwrap_or(1);
                            text.push_str(&format_number(
                                value,
                                shown.map_or("decimal", |(l, _)| l.format.as_str()),
                            ));
                        }
                        _ => text.push(c),
                    }
                }
                clean_label(&text, MAX_MARKER_BYTES)
            }
        };
        Ok(Some(Item {
            ordered,
            marker: marker.map(|marker| fit(&marker)),
        }))
    }
}

/// The abstract list `abstract_id` stands for, through at most
/// [`MAX_LINKS`] `numStyleLink`s: `None` when a link names nothing.
fn target_of(
    abstracts: &HashMap<u32, Abstract>,
    nums: &HashMap<u32, Num>,
    styles: &Styles,
    mut abstract_id: u32,
) -> Result<Option<u32>, DocxError> {
    for _ in 0..=MAX_LINKS {
        let Some(found) = abstracts.get(&abstract_id) else {
            return Ok(None);
        };
        let Some(link) = &found.style_link else {
            return Ok(Some(abstract_id));
        };
        let next = styles
            .num_of(link)
            .and_then(|num| nums.get(&num))
            .map(|num| num.abstract_id);
        match next {
            Some(next) if next != abstract_id => abstract_id = next,
            _ => return Ok(None),
        }
    }
    Err(DocxError::Malformed)
}

fn fit(marker: &str) -> String {
    let mut end = marker.len().min(MAX_MARKER_BYTES);
    while !marker.is_char_boundary(end) {
        end -= 1;
    }
    marker[..end].to_owned()
}

/// A bullet as written, unless it is a symbol font's private character.
fn bullet(text: &str) -> String {
    let shown: String = text
        .chars()
        .filter(|c| !matches!(*c as u32, 0xE000..=0xF8FF) && !c.is_control())
        .collect();
    clean_label(&shown, MAX_MARKER_BYTES).unwrap_or_else(|| "•".to_owned())
}

/// `value` in a numbering format; any format this reader does not draw is
/// decimal.
pub(super) fn format_number(value: u32, format: &str) -> String {
    match format {
        "decimalZero" if value < 10 => format!("0{value}"),
        "lowerLetter" => letters(value, b'a'),
        "upperLetter" => letters(value, b'A'),
        "lowerRoman" => roman(value).map_or_else(|| value.to_string(), |r| r.to_lowercase()),
        "upperRoman" => roman(value).unwrap_or_else(|| value.to_string()),
        _ => value.to_string(),
    }
}

/// Word's letters: a…z, then aa…zz, then aaa; at most 780 deep.
fn letters(value: u32, base: u8) -> String {
    if value == 0 {
        return "0".to_owned();
    }
    let index = (value - 1) % 26;
    let count = ((value - 1) / 26 + 1).min(30) as usize;
    char::from(base + index as u8).to_string().repeat(count)
}

fn roman(mut value: u32) -> Option<String> {
    if value == 0 || value > 3999 {
        return None;
    }
    const DIGITS: [(u32, &str); 13] = [
        (1000, "M"),
        (900, "CM"),
        (500, "D"),
        (400, "CD"),
        (100, "C"),
        (90, "XC"),
        (50, "L"),
        (40, "XL"),
        (10, "X"),
        (9, "IX"),
        (5, "V"),
        (4, "IV"),
        (1, "I"),
    ];
    let mut out = String::new();
    for (step, digits) in DIGITS {
        while value >= step {
            out.push_str(digits);
            value -= step;
        }
    }
    Some(out)
}

fn abstract_num(xml: &mut Xml<'_>, tag: &Tag) -> Result<Abstract, DocxError> {
    let mut out = Abstract::default();
    xml.children(tag, |xml, child| {
        if child.is(Ns::W, "lvl") {
            let at = child.w("ilvl").and_then(|at| at.parse::<usize>().ok());
            let parsed = level(xml, &child)?;
            if let Some(at) = at.filter(|at| *at < LEVELS) {
                out.levels[at].get_or_insert(parsed);
            }
            return Ok(());
        }
        if child.is(Ns::W, "numStyleLink") {
            out.style_link = reference(&child, "val");
        }
        xml.skip(&child)
    })?;
    Ok(out)
}

fn num(xml: &mut Xml<'_>, tag: &Tag) -> Result<Num, DocxError> {
    let mut out = Num::default();
    xml.children(tag, |xml, child| {
        if child.is(Ns::W, "abstractNumId") {
            out.abstract_id = child
                .w("val")
                .and_then(|id| id.parse().ok())
                .unwrap_or(u32::MAX);
        } else if child.is(Ns::W, "lvlOverride") {
            let Some(at) = child
                .w("ilvl")
                .and_then(|at| at.parse::<usize>().ok())
                .filter(|at| *at < LEVELS)
            else {
                return xml.skip(&child);
            };
            return xml.children(&child, |xml, part| {
                if part.is(Ns::W, "startOverride") {
                    out.starts[at] = part.w("val").and_then(|start| start.parse().ok());
                } else if part.is(Ns::W, "lvl") {
                    out.levels[at] = Some(level(xml, &part)?);
                    return Ok(());
                }
                xml.skip(&part)
            });
        }
        xml.skip(&child)
    })?;
    Ok(out)
}

fn level(xml: &mut Xml<'_>, tag: &Tag) -> Result<Level, DocxError> {
    let mut out = Level {
        start: 1,
        format: "decimal".to_owned(),
        text: String::new(),
        restart: None,
    };
    xml.children(tag, |xml, child| {
        if child.is(Ns::W, "start") {
            out.start = child
                .w("val")
                .and_then(|start| start.parse().ok())
                .unwrap_or(1);
        } else if child.is(Ns::W, "numFmt") {
            out.format = child.w("val").unwrap_or("decimal").to_owned();
        } else if child.is(Ns::W, "lvlText") {
            out.text = template(child.w("val").unwrap_or_default());
        } else if child.is(Ns::W, "lvlRestart") {
            out.restart = child.w("val").and_then(|val| val.parse().ok());
        }
        xml.skip(&child)
    })?;
    Ok(out)
}

/// A `lvlText` template cut to [`MAX_TEMPLATE_BYTES`] on a character, as it
/// is read: no longer template is ever kept or expanded.
fn template(text: &str) -> String {
    let mut end = text.len().min(MAX_TEMPLATE_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}
