//! A DOCX's styles, resolved once into what the reader draws: heading
//! levels, quotes and code, list numbering, and bold and italic
//! (docs/guidelines/text.md T7; docs/guidelines/envelopes.md E1–E3;
//! docs/guidelines/delivery.md D11–D13).
//!
//! At most [`MAX_STYLES`] styles; each `basedOn` chain is at most
//! [`MAX_CHAIN`] long and a cycle is malformed, so a hostile chain costs
//! nothing later. A style id or reference longer than [`MAX_STYLE_ID`]
//! names nothing, and the default paragraph style is resolved once, so a
//! paragraph's lookups stay small. Colour, size, font, underline and
//! highlight are never read (T5: no styles chosen by the sender).

use std::collections::HashMap;

use super::package::{MAX_SMALL_PART, Package, PartKind};
use super::xml::{Ns, Tag, Xml};
use super::zip::{Count, Zip};
use super::{Budget, DocxError};

/// A document has at most this many styles.
pub const MAX_STYLES: usize = 4096;
/// A `basedOn` chain is at most this many styles long.
pub const MAX_CHAIN: usize = 16;
/// A style id, and any reference to one, is at most this many bytes; a
/// longer one names nothing.
pub const MAX_STYLE_ID: usize = 256;

/// What a style says, before or after its chain is resolved.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Style {
    pub heading: Option<u8>,
    pub quote: bool,
    pub code: bool,
    pub num: Option<(u32, u8)>,
    pub strong: Option<bool>,
    pub emphasis: Option<bool>,
}

struct Raw {
    based_on: Option<String>,
    own: Style,
}

/// Styles by id, each resolved through its chain.
#[derive(Default)]
pub(super) struct Styles {
    resolved: HashMap<String, Style>,
    /// The default paragraph style, resolved once.
    default_para: Style,
    defaults: Style,
}

impl Styles {
    pub fn read(zip: &mut Zip<'_>, package: &Package, budget: &Budget) -> Result<Self, DocxError> {
        let Some(name) = package.part_of(PartKind::Styles) else {
            return Ok(Self::default());
        };
        let Some(part) = zip.part(name, MAX_SMALL_PART, Count::Text)? else {
            return Ok(Self::default());
        };
        let mut raw: HashMap<String, Raw> = HashMap::new();
        let mut default_para: Option<String> = None;
        let mut styles = Self::default();
        let mut xml = Xml::new(&part, budget)?;
        let root = xml.root()?;
        xml.children(&root, |xml, tag| {
            if tag.is(Ns::W, "docDefaults") {
                styles.defaults = defaults(xml, &tag)?;
                return Ok(());
            }
            // A style whose id is longer than any reference may be is
            // never named, so it is never read.
            let Some(id) = tag
                .is(Ns::W, "style")
                .then(|| reference(&tag, "styleId"))
                .flatten()
            else {
                return xml.skip(&tag);
            };
            if tag.w("type") == Some("paragraph") && tag.w("default").is_some_and(on) {
                default_para.get_or_insert_with(|| id.clone());
            }
            let parsed = style(xml, &tag)?;
            if raw.len() == MAX_STYLES {
                return Err(DocxError::TooLarge);
            }
            raw.entry(id).or_insert(parsed);
            Ok(())
        })?;
        xml.end()?;
        for id in raw.keys() {
            styles.resolved.insert(id.clone(), chain(&raw, id)?);
        }
        styles.default_para = default_para
            .and_then(|id| styles.resolved.get(&id).cloned())
            .unwrap_or_default();
        Ok(styles)
    }

    /// A paragraph style by id, else the default paragraph style.
    pub fn para(&self, id: Option<&str>) -> Style {
        match id {
            Some(id) => self.resolved.get(id).cloned().unwrap_or_default(),
            None => self.default_para.clone(),
        }
    }

    /// A character style by id.
    pub fn run(&self, id: Option<&str>) -> Style {
        id.and_then(|id| self.resolved.get(id))
            .cloned()
            .unwrap_or_default()
    }

    /// The document's own defaults for runs.
    pub fn defaults(&self) -> &Style {
        &self.defaults
    }

    /// The list a numbering style names, for `numStyleLink`.
    pub fn num_of(&self, id: &str) -> Option<u32> {
        self.resolved
            .get(id)
            .and_then(|style| style.num)
            .map(|(num, _)| num)
    }
}

fn on(value: &str) -> bool {
    !matches!(value, "0" | "false" | "off")
}

/// A style resolved through its `basedOn` chain: the nearest style that
/// says something wins.
fn chain(raw: &HashMap<String, Raw>, id: &str) -> Result<Style, DocxError> {
    let mut seen: Vec<&str> = Vec::new();
    let mut out = Style::default();
    let mut at = Some(id);
    while let Some(id) = at {
        if seen.contains(&id) {
            return Err(DocxError::Malformed);
        }
        if seen.len() == MAX_CHAIN {
            return Err(DocxError::Malformed);
        }
        seen.push(id);
        let Some(style) = raw.get(id) else {
            break;
        };
        let own = &style.own;
        out.heading = out.heading.or(own.heading);
        out.quote |= own.quote && out.heading.is_none();
        out.code |= own.code && out.heading.is_none();
        out.num = out.num.or(own.num);
        out.strong = out.strong.or(own.strong);
        out.emphasis = out.emphasis.or(own.emphasis);
        at = style.based_on.as_deref();
    }
    Ok(out)
}

fn style(xml: &mut Xml<'_>, tag: &Tag) -> Result<Raw, DocxError> {
    let mut raw = Raw {
        based_on: None,
        own: Style::default(),
    };
    xml.children(tag, |xml, child| {
        if child.is(Ns::W, "name") {
            classify(&mut raw.own, child.w("val").unwrap_or_default());
        } else if child.is(Ns::W, "basedOn") {
            raw.based_on = reference(&child, "val");
        } else if child.is(Ns::W, "pPr") {
            return para_props(xml, &child, &mut raw.own).map(drop);
        } else if child.is(Ns::W, "rPr") {
            return run_props(xml, &child, &mut raw.own).map(drop);
        }
        xml.skip(&child)
    })?;
    Ok(raw)
}

/// Built-in names, as Word writes them in any letter case.
fn classify(style: &mut Style, name: &str) {
    let name = name.to_lowercase();
    match name.as_str() {
        "title" => style.heading = Some(1),
        "quote" | "intense quote" => style.quote = true,
        "html preformatted" | "source code" | "code" | "html code" => style.code = true,
        _ => {
            if let Some(level) = name
                .strip_prefix("heading ")
                .and_then(|level| level.parse::<u8>().ok())
                .filter(|level| (1..=6).contains(level))
            {
                style.heading = Some(level);
            }
        }
    }
}

/// A paragraph's or style's `w:pPr`: outline level and numbering; the
/// paragraph style it names, if any.
pub(super) fn para_props(
    xml: &mut Xml<'_>,
    tag: &Tag,
    style: &mut Style,
) -> Result<Option<String>, DocxError> {
    let mut named = None;
    xml.children(tag, |xml, child| {
        if child.is(Ns::W, "pStyle") {
            named = reference(&child, "val");
        } else if child.is(Ns::W, "outlineLvl") {
            if let Some(level) = child
                .w("val")
                .and_then(|level| level.parse::<u8>().ok())
                .filter(|level| *level <= 5)
            {
                style.heading.get_or_insert(level + 1);
            }
        } else if child.is(Ns::W, "numPr") {
            let mut num = None;
            let mut level = 0u8;
            xml.children(&child, |xml, part| {
                if part.is(Ns::W, "numId") {
                    num = part.w("val").and_then(|id| id.parse::<u32>().ok());
                } else if part.is(Ns::W, "ilvl") {
                    level = part
                        .w("val")
                        .and_then(|level| level.parse::<u8>().ok())
                        .unwrap_or(0)
                        .min(8);
                }
                xml.skip(&part)
            })?;
            if let Some(num) = num {
                style.num = Some((num, level));
            }
            return Ok(());
        }
        xml.skip(&child)
    })?;
    Ok(named)
}

/// A run's or style's `w:rPr`: bold and italic, never a tracked change's
/// old properties; the character style it names, if any.
pub(super) fn run_props(
    xml: &mut Xml<'_>,
    tag: &Tag,
    style: &mut Style,
) -> Result<Option<String>, DocxError> {
    let mut named = None;
    xml.children(tag, |xml, child| {
        if child.is(Ns::W, "rStyle") {
            named = reference(&child, "val");
        } else if child.is(Ns::W, "b") {
            style.strong = Some(child.on());
        } else if child.is(Ns::W, "i") {
            style.emphasis = Some(child.on());
        }
        xml.skip(&child)
    })?;
    Ok(named)
}

fn defaults(xml: &mut Xml<'_>, tag: &Tag) -> Result<Style, DocxError> {
    let mut style = Style::default();
    xml.children(tag, |xml, child| {
        if child.is(Ns::W, "rPrDefault") {
            return xml.children(&child, |xml, props| {
                if props.is(Ns::W, "rPr") {
                    return run_props(xml, &props, &mut style).map(drop);
                }
                xml.skip(&props)
            });
        }
        xml.skip(&child)
    })?;
    Ok(style)
}

/// A style id or a reference to one, when it is short enough to name a
/// style; looking one up then costs at most [`MAX_STYLE_ID`] bytes.
pub(super) fn reference(tag: &Tag, attr: &str) -> Option<String> {
    tag.w(attr)
        .filter(|id| id.len() <= MAX_STYLE_ID)
        .map(str::to_owned)
}
