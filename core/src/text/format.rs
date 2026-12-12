//! Format v1 and the software subset as blocks of runs over the source
//! (docs/guidelines/text.md T5; docs/guidelines/envelopes.md E6).
//!
//! The source stays the message: a sender's optional `text_format` only
//! selects a grammar, and these blocks are derived on the reading device
//! from the stored source and its authenticated author, never sent or
//! stored. Every run is a range of the source drawn as text; links are the
//! occurrences of the one scanner in `links.rs`, read from the same scan.

use std::ops::Range;

use serde::{Deserialize, Serialize};

use super::MAX_TEXT_BYTES;
use super::links::{Occurrence, Syntax, code, scan_links, scan_with};
use crate::outcome::{DraftLink, DraftText, ListItem, TextBlock, TextMode, TextRun};

pub(in crate::text) mod blocks;
mod inline;

use blocks::Inline;
/// Where a document may be paged: v1 block starts (text.md T6).
pub(crate) use blocks::{block_starts, first_heading};
#[cfg(test)]
mod tests;

/// At most this many blocks in one text; more is shown literally.
pub const MAX_BLOCKS: usize = 256;
/// At most this many runs in one text; more is shown literally.
pub const MAX_RUNS: usize = 2048;

/// A grammar a sender chooses, carried as the envelope's `text_format` and
/// a stored marker beside the source.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub enum TextFormat {
    V1,
}

impl From<TextFormat> for u8 {
    fn from(_: TextFormat) -> u8 {
        1
    }
}

impl TryFrom<u8> for TextFormat {
    type Error = &'static str;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(TextFormat::V1),
            _ => Err("unknown text format"),
        }
    }
}

impl TextFormat {
    /// The format a stored or received marker names, when this release
    /// knows it; an unknown marker names none.
    pub fn known(marker: Option<u8>) -> Option<TextFormat> {
        marker.and_then(|marker| TextFormat::try_from(marker).ok())
    }
}

/// How a text is drawn: an explicit marker decides alone (an unknown one is
/// literal for every author); without one, only an authenticated agent's
/// text is software text. A marker never makes its sender software.
pub fn mode(marker: Option<u8>, software: bool) -> TextMode {
    match marker {
        Some(1) => TextMode::V1,
        Some(_) => TextMode::Literal,
        None if software => TextMode::Software,
        None => TextMode::Literal,
    }
}

pub fn syntax(mode: TextMode) -> Syntax {
    match mode {
        TextMode::Literal => Syntax::Literal,
        TextMode::Software => Syntax::Software,
        TextMode::V1 => Syntax::V1,
    }
}

/// A text's links and blocks, with the mode they are drawn in. A v1 text
/// over the block or run bound is drawn literally; an agent's software text
/// stays software with no blocks, drawn by the legacy software renderer
/// from its source as before v1. Either keeps the links its grammar found,
/// as its Links page and link actions read them.
pub struct Projection<'a> {
    pub mode: TextMode,
    pub links: Vec<Occurrence<'a>>,
    pub blocks: Vec<TextBlock>,
}

pub fn project(source: &str, mode: TextMode) -> Projection<'_> {
    if mode == TextMode::Literal || source.len() > MAX_TEXT_BYTES {
        return Projection {
            mode: TextMode::Literal,
            links: scan_links(source, Syntax::Literal),
            blocks: Vec::new(),
        };
    }
    let code = code::scan(source, syntax(mode));
    let links = scan_with(source, &code);
    match Reader::new(source, mode, &code, &links).read() {
        Some(blocks) => Projection {
            mode,
            links,
            blocks,
        },
        None => Projection {
            mode: match mode {
                TextMode::Software => TextMode::Software,
                _ => TextMode::Literal,
            },
            links,
            blocks: Vec::new(),
        },
    }
}

/// The composer's preview of a draft: cleaned as a send would clean it,
/// measured against T2 and projected in the chosen grammar. Pure: nothing
/// is stored, fetched or resolved.
pub fn draft(raw: &str, format: Option<TextFormat>) -> DraftText {
    let text = super::clean_text(raw);
    if text.is_empty() {
        return DraftText::Empty;
    }
    let bytes = u32::try_from(text.len()).unwrap_or(u32::MAX);
    if text.len() > MAX_TEXT_BYTES {
        return DraftText::TooLong { bytes };
    }
    let mode = format.map_or(TextMode::Literal, |_| TextMode::V1);
    let Projection {
        mode,
        links,
        blocks,
    } = project(&text, mode);
    let links = links
        .into_iter()
        .map(|link| DraftLink {
            start: link.utf16.start,
            end: link.utf16.end,
            host: link.host,
        })
        .collect();
    DraftText::Ok {
        text,
        bytes,
        text_mode: mode,
        blocks,
        links,
    }
}

/// UTF-16 positions of byte offsets visited in source order.
struct Units<'a> {
    source: &'a str,
    byte: usize,
    unit: u32,
}

impl Units<'_> {
    fn at(&mut self, byte: usize) -> u32 {
        if byte < self.byte {
            self.byte = 0;
            self.unit = 0;
        }
        if let Some(step) = self.source.get(self.byte..byte) {
            self.unit += step.encode_utf16().count() as u32;
            self.byte = byte;
        }
        self.unit
    }
}

struct Reader<'s, 'c> {
    source: &'s str,
    v1: bool,
    code: &'c code::Code,
    links: &'c [Occurrence<'s>],
    /// The first code span and link not yet behind the block being read:
    /// blocks come in source order, so each is looked at about once.
    next_span: usize,
    next_link: usize,
    units: Units<'s>,
    blocks: Vec<TextBlock>,
    runs: usize,
}

impl<'s, 'c> Reader<'s, 'c> {
    fn new(
        source: &'s str,
        mode: TextMode,
        code: &'c code::Code,
        links: &'c [Occurrence<'s>],
    ) -> Self {
        Reader {
            source,
            v1: mode == TextMode::V1,
            code,
            links,
            next_span: 0,
            next_link: 0,
            units: Units {
                source,
                byte: 0,
                unit: 0,
            },
            blocks: Vec::new(),
            runs: 0,
        }
    }

    /// The prose between fences as `blocks::group` reads it, the same
    /// ranges the scanner read, and each fence as a code block.
    fn read(mut self) -> Option<Vec<TextBlock>> {
        let mut prose = 0;
        for fence in &self.code.fences {
            self.prose(prose..fence.whole.start)?;
            let start = self.units.at(fence.body.start);
            let end = self.units.at(fence.body.end);
            let language = code::language(&self.source[fence.info.clone()]);
            self.push(TextBlock::Code {
                start,
                end,
                language,
            })?;
            prose = fence.whole.end;
        }
        self.prose(prose..self.source.len())?;
        Some(self.blocks)
    }

    fn prose(&mut self, prose: Range<usize>) -> Option<()> {
        let (source, v1) = (self.source, self.v1);
        blocks::group(source, prose, v1, |block| self.block(block))
    }

    fn block(&mut self, block: Inline) -> Option<()> {
        match block {
            Inline::Heading(level, range) => {
                let runs = self.runs(&[range])?;
                self.push(TextBlock::Heading { level, runs })
            }
            Inline::Paragraph(range) => {
                let runs = self.runs(&[range])?;
                self.push(TextBlock::Paragraph { runs })
            }
            Inline::Quote(lines) => {
                // The line feeds between quoted lines are runs of their own.
                let mut segments = Vec::with_capacity(lines.len() * 2);
                for (index, line) in lines.iter().enumerate() {
                    if index > 0 {
                        let feed = self.source[..line.start].rfind('\n').unwrap_or(line.start);
                        segments.push(feed..feed + 1);
                    }
                    segments.push(line.clone());
                }
                let runs = self.runs(&segments)?;
                self.push(TextBlock::Quote { runs })
            }
            Inline::List(ordered, entries) => {
                let mut items = Vec::with_capacity(entries.len());
                for (number, range) in entries {
                    let runs = self.runs(&[range])?;
                    items.push(ListItem::v1(number, runs));
                }
                self.push(TextBlock::List { ordered, items })
            }
        }
    }

    fn push(&mut self, block: TextBlock) -> Option<()> {
        (self.blocks.len() < MAX_BLOCKS).then(|| self.blocks.push(block))
    }

    /// The runs of one block's `segments`, given only the code spans and
    /// links that lie in it.
    fn runs(&mut self, segments: &[Range<usize>]) -> Option<Vec<TextRun>> {
        let bounds = match (segments.first(), segments.last()) {
            (Some(first), Some(last)) => first.start..last.end,
            _ => return Some(Vec::new()),
        };
        let links = inside(self.links, &mut self.next_link, &bounds, |link| &link.bytes);
        let runs = if self.v1 {
            let spans = inside(&self.code.spans, &mut self.next_span, &bounds, |span| span);
            inline::v1(self.source, spans, links, segments, &mut self.units)
        } else {
            inline::plain(links, segments, &mut self.units)
        };
        self.runs += runs.len();
        (self.runs <= MAX_RUNS).then_some(runs)
    }
}

/// The source-ordered `items` that start inside `bounds`, from `next` on;
/// `next` moves past every item that ends before them.
fn inside<'a, T>(
    items: &'a [T],
    next: &mut usize,
    bounds: &Range<usize>,
    range: impl Fn(&T) -> &Range<usize>,
) -> &'a [T] {
    while items.get(*next).is_some_and(|item| {
        inline::note_considered();
        range(item).end <= bounds.start
    }) {
        *next += 1;
    }
    let from = *next;
    let mut to = from;
    while items.get(to).is_some_and(|item| {
        inline::note_considered();
        range(item).start < bounds.end
    }) {
        to += 1;
    }
    &items[from..to]
}
