//! A markdown document as pages a message's bounds already hold
//! (docs/guidelines/text.md T4–T6).
//!
//! Pages are windows of the cleaned source of at most 8192 bytes, cut
//! greedily where a v1 block starts outside a fence. A fence too long for a
//! page is cut at its lines into pages that are one code block each, never
//! read again as prose; a paragraph or line too long is cut at a line, then
//! at a grapheme. Each other page goes through the unchanged v1 projection,
//! so T4's 20 links and T5's 256 blocks and 2048 runs bound a page exactly
//! as they bound a message, and a page over them is drawn literally. Two
//! neighbouring pages are longer together than one page may be, except
//! around a fence cut into pieces, so an ordinary 1 MiB source has fewer
//! than 256 pages; one that would need more is too large to read.

use std::ops::Range;

use sha2::{Digest, Sha256};
use unicode_segmentation::UnicodeSegmentation;

use super::{MAX_OUTLINE, MAX_PAGES, OUTLINE_LABEL_CHARS, OutlineEntry, PAGE_MAX_BYTES};
use crate::outcome::{TextBlock, TextMode};
use crate::text::clean_label;
use crate::text::format::{self, Projection, block_starts};
use crate::text::links::{FenceLines, Occurrence, fence_lines};

/// Pages built from blocks a native parser feeds (DOCX, text.md T7).
pub(crate) mod fed;

/// One page: its window of the source; for a piece of a fence too long for
/// one page, that fence's language (`Some(None)` when it names none); and
/// whether a forced cut bounds it, so it is drawn literally with no links.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Page {
    pub range: Range<usize>,
    pub code: Option<Option<String>>,
    pub literal: bool,
}

/// A page as the reader draws it.
pub(crate) struct Projected<'a> {
    pub text: &'a str,
    pub mode: TextMode,
    pub blocks: Vec<TextBlock>,
    pub links: Vec<Occurrence<'a>>,
}

/// The pages of a cleaned source, in order; `None` past [`MAX_PAGES`].
pub(crate) fn paginate(source: &str) -> Option<Vec<Page>> {
    let fences = fence_lines(source);
    let cuts = boundaries(source, &fences);
    let mut forced = Forced::default();
    let mut pages = Vec::new();
    let mut at = 0;
    let mut next = 0;
    // A cut inside a paragraph or a line may split a token or a code span
    // (T4, T5): the pages on both sides of it are drawn literally.
    let mut after_forced = false;
    while at < source.len() {
        if pages.len() > MAX_PAGES {
            return None;
        }
        while cuts.get(next).is_some_and(|&cut| cut <= at) {
            next += 1;
        }
        let limit = at + PAGE_MAX_BYTES;
        if cuts.get(next).is_some_and(|&cut| cut <= limit) {
            while cuts.get(next + 1).is_some_and(|&cut| cut <= limit) {
                next += 1;
            }
            let end = cuts[next];
            pages.push(Page {
                range: at..end,
                code: None,
                literal: after_forced,
            });
            after_forced = false;
            at = end;
            continue;
        }
        let at_fence = fences.partition_point(|fence| fence.whole.start < at);
        if let Some(fence) = fences.get(at_fence).filter(|fence| fence.whole.start == at) {
            split_fence(source, fence, &mut forced, &mut pages);
            after_forced = false;
            at = fence.whole.end;
            continue;
        }
        let end = forced.cut(source, at, limit);
        pages.push(Page {
            range: at..end,
            code: None,
            literal: true,
        });
        after_forced = true;
        at = end;
    }
    // Only an opening fence line too long for a page: one bounded page of
    // it, drawn literally, so a document is never zero pages.
    if pages.is_empty() && !source.is_empty() {
        pages.push(Page {
            range: 0..forced.cut(source, 0, PAGE_MAX_BYTES),
            code: None,
            literal: true,
        });
    }
    (pages.len() <= MAX_PAGES).then_some(pages)
}

/// Where a block may start: each fence's first line and the line after it,
/// and each v1 block start between fences, as the v1 grammar groups lines
/// (a `# ` line alone is paragraph text, not a heading); then the end of
/// the source. Ascending, each after 0.
pub(crate) fn boundaries(source: &str, fences: &[FenceLines]) -> Vec<usize> {
    let mut cuts = Vec::new();
    let mut prose = 0;
    let end = source.len()..source.len();
    for whole in fences.iter().map(|fence| fence.whole.clone()).chain([end]) {
        block_starts(source, prose..whole.start, |start| cuts.push(start));
        cuts.push(whole.start);
        cuts.push(whole.end);
        prose = whole.end;
    }
    cuts.retain(|&cut| cut > 0);
    cuts.dedup();
    cuts
}

fn split_fence(source: &str, fence: &FenceLines, forced: &mut Forced, pages: &mut Vec<Page>) {
    let mut at = fence.body.start;
    while at < fence.body.end {
        let limit = at + PAGE_MAX_BYTES;
        let end = if limit >= fence.body.end {
            fence.body.end
        } else {
            forced.cut(source, at, limit)
        };
        pages.push(Page {
            range: at..end,
            code: Some(fence.language.clone()),
            literal: false,
        });
        at = end;
    }
}

/// The start of the last line that begins after `from` and by `limit`.
pub(crate) fn line_cut(source: &str, from: usize, limit: usize) -> Option<usize> {
    let window = source.get(from..floor(source, limit))?;
    window
        .rfind('\n')
        .map(|found| from + found + 1)
        .filter(|&cut| cut > from)
}

/// Cuts where no block may start: at a line, else at a grapheme. A cluster
/// longer than a page is found once and then cut at characters, so a 1 MiB
/// cluster is segmented once, not once a page.
#[derive(Default)]
struct Forced {
    cluster: Option<Range<usize>>,
}

impl Forced {
    fn cut(&mut self, source: &str, from: usize, limit: usize) -> usize {
        line_cut(source, from, limit).unwrap_or_else(|| self.grapheme(source, from, limit))
    }

    /// The last extended grapheme boundary after `from` and by `limit`. Only
    /// a cluster longer than a page is remembered and cut at characters; the
    /// page that holds its remainder keeps filling after it.
    fn grapheme(&mut self, source: &str, from: usize, limit: usize) -> usize {
        let mut start = from;
        if let Some(cluster) = self.cluster.clone().filter(|c| c.contains(&from)) {
            if limit < cluster.end {
                return char_cut(source, from, limit);
            }
            self.cluster = None;
            start = cluster.end;
        }
        let mut end = start;
        for (offset, cluster) in source[start..].grapheme_indices(true) {
            note_scanned(cluster.len());
            let after = start + offset + cluster.len();
            if after > limit {
                if cluster.len() > PAGE_MAX_BYTES {
                    self.cluster = Some(start + offset..after);
                }
                break;
            }
            end = after;
        }
        if end > from {
            end
        } else {
            char_cut(source, from, limit)
        }
    }
}

/// The last character boundary after `from` and by `limit`; never empty.
fn char_cut(source: &str, from: usize, limit: usize) -> usize {
    let cut = floor(source, limit);
    if cut > from {
        return cut;
    }
    source[from..]
        .chars()
        .next()
        .map_or(source.len(), |c| from + c.len_utf8())
}

#[cfg(test)]
thread_local! {
    /// Bytes of clusters segmented, for the bounded-work test.
    pub(crate) static SCANNED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn note_scanned(_bytes: usize) {
    #[cfg(test)]
    SCANNED.with(|count| count.set(count.get() + _bytes));
}

/// The last character boundary at or before `at`.
pub(crate) fn floor(source: &str, at: usize) -> usize {
    let mut at = at.min(source.len());
    while !source.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// A page projected as a message is: v1 within T4 and T5, or one code
/// block for a piece of a fence.
pub(crate) fn project<'a>(source: &'a str, page: &Page) -> Projected<'a> {
    let text = &source[page.range.clone()];
    if page.literal {
        return Projected {
            text,
            mode: TextMode::Literal,
            blocks: Vec::new(),
            links: Vec::new(),
        };
    }
    if let Some(language) = &page.code {
        return Projected {
            text,
            mode: TextMode::V1,
            blocks: vec![TextBlock::Code {
                start: 0,
                end: text.encode_utf16().count() as u32,
                language: language.clone(),
            }],
            links: Vec::new(),
        };
    }
    let Projection {
        mode,
        links,
        blocks,
    } = format::project(text, TextMode::V1);
    Projected {
        text,
        mode,
        blocks,
        links,
    }
}

/// The headings of every page, in order, at most [`MAX_OUTLINE`].
pub(crate) fn outline(source: &str, pages: &[Page]) -> Vec<OutlineEntry> {
    let mut entries = Vec::new();
    for (number, page) in pages.iter().enumerate() {
        if page.code.is_some() {
            continue;
        }
        let projected = project(source, page);
        let mut units = Utf16::new(projected.text);
        for (block, drawn) in projected.blocks.iter().enumerate() {
            let TextBlock::Heading { level, runs } = drawn else {
                continue;
            };
            let mut label = String::new();
            for run in runs {
                let start = units.byte(run.start);
                let end = units.byte(run.end);
                label.push_str(projected.text.get(start..end).unwrap_or_default());
            }
            let Some(text) = clean_label(&label, OUTLINE_LABEL_CHARS) else {
                continue;
            };
            entries.push(OutlineEntry {
                page: number as u32,
                block: block as u32,
                level: *level,
                text,
            });
            if entries.len() == MAX_OUTLINE {
                return entries;
            }
        }
    }
    entries
}

/// Byte offsets of UTF-16 positions visited mostly in order.
struct Utf16<'a> {
    text: &'a str,
    byte: usize,
    unit: u32,
}

impl<'a> Utf16<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            byte: 0,
            unit: 0,
        }
    }

    fn byte(&mut self, unit: u32) -> usize {
        if unit < self.unit {
            self.byte = 0;
            self.unit = 0;
        }
        for c in self.text[self.byte..].chars() {
            if self.unit >= unit {
                break;
            }
            self.unit += c.len_utf16() as u32;
            self.byte += c.len_utf8();
        }
        self.byte
    }
}

/// Names one page of one cached copy: the first 8 bytes of SHA-256 over
/// the copy's stamp, the attachment, the page and its text, as hex. A
/// replaced or re-cut copy voids a link read from the old page.
pub(crate) fn revision(stamp: &str, index: u32, page: u32, text: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(stamp.as_bytes());
    hash.update([0]);
    hash.update(index.to_be_bytes());
    hash.update(page.to_be_bytes());
    hash.update(text.as_bytes());
    let digest = hash.finalize();
    digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
