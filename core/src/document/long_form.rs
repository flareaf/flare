//! A long form: a markdown source longer than a message, sent as its
//! opening as a v1 caption over the whole as one `text/markdown` file
//! (docs/guidelines/envelopes.md E10; docs/guidelines/text.md T2, T6).
//!
//! Everything here is pure, so a person's composer and an agent's host send
//! the same excerpt, name and refusals, and every reader checks a received
//! excerpt against the source the same way.

use super::pages::{boundaries, floor, paginate};
use super::{EXCERPT_MAX_BYTES, EXCERPT_MAX_LINES, LONG_FORM_MAX_BYTES};
use crate::text::format::first_heading as v1_heading;
use crate::text::links::{fence_lines, uncuttable};
use crate::text::{MAX_TEXT_BYTES, clean_label, clean_text};

/// A file name is cut to this many characters before `.md`.
const NAME_CHARS: usize = 64;
/// A title is at most this many characters.
const TITLE_CHARS: usize = 128;
/// Bytes past the excerpt's budget read to classify its cuts: the lines and
/// the block a cut sits in, for any ordinary text. A cut the window can't
/// decide fails closed, so checking a received excerpt costs the same
/// whatever follows it (T6).
const EXCERPT_WINDOW: usize = 8192;

/// A long form ready to send: its cleaned source, the excerpt that opens
/// it, its file name and the first heading as its title.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct LongForm {
    pub excerpt: String,
    pub source: String,
    pub name: String,
    pub title: Option<String>,
    pub pages: u32,
}

/// Why a text is no long form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// Nothing but whitespace or hidden characters.
    Empty,
    /// It fits one message (T2): send it as text.
    NotLong,
    /// Over [`LONG_FORM_MAX_BYTES`] after cleaning, or more pages than a
    /// reader opens.
    TooLong { bytes: usize },
    /// No opening fits the excerpt's budget without cutting a word or a
    /// code span: readers would see a file with no caption.
    NoExcerpt,
}

/// Cleans `markdown` as a text is cleaned (T2) and cuts its excerpt.
pub(crate) fn prepare(markdown: &str) -> Result<LongForm, Refusal> {
    let source = clean_text(markdown);
    if source.is_empty() {
        return Err(Refusal::Empty);
    }
    if source.len() <= MAX_TEXT_BYTES {
        return Err(Refusal::NotLong);
    }
    if source.len() > LONG_FORM_MAX_BYTES {
        return Err(Refusal::TooLong {
            bytes: source.len(),
        });
    }
    let Some(pages) = paginate(&source) else {
        return Err(Refusal::TooLong {
            bytes: source.len(),
        });
    };
    let excerpt = excerpt(&source);
    if excerpt.is_empty() {
        return Err(Refusal::NoExcerpt);
    }
    let heading = first_heading(&source);
    let name = heading
        .map(|text| text.replace(['/', '\\'], "-"))
        .and_then(|text| clean_label(&text, NAME_CHARS))
        .and_then(|text| crate::media::clean_file_name(&format!("{text}.md")))
        .unwrap_or_else(|| "Document.md".to_owned());
    Ok(LongForm {
        excerpt,
        title: heading.and_then(|text| clean_label(text, TITLE_CHARS)),
        name,
        pages: pages.len() as u32,
        source,
    })
}

/// The longest prefix ending where a v1 block starts outside a fence,
/// within [`EXCERPT_MAX_BYTES`] and [`EXCERPT_MAX_LINES`]. Failing that, a
/// cut of its own that can make no link the whole text does not have
/// (T4, T5): at the last whitespace within both bounds that is not inside
/// a code span or a `[label](…)` construct of its block, so it ends no
/// word and opens nothing. Cleaned again, so it ends on words; empty when
/// nothing is safe. Only [`EXCERPT_WINDOW`] bytes past the budget are read:
/// a cut whose line or block runs past them is decided conservatively.
pub(crate) fn excerpt(source: &str) -> String {
    let head = &source[..floor(source, EXCERPT_MAX_BYTES)];
    let lines = head
        .match_indices('\n')
        .nth(EXCERPT_MAX_LINES - 1)
        .map_or(source.len(), |(at, _)| at + 1);
    let limit = EXCERPT_MAX_BYTES.min(lines);
    let scan = &source[..floor(source, limit + EXCERPT_WINDOW)];
    let whole = scan.len() == source.len();
    // A line the window cuts short can't be classified: no block starts
    // there, and nothing after it is known.
    let complete = if whole {
        scan.len()
    } else {
        scan.rfind('\n').map_or(0, |at| at + 1)
    };
    let known = |cut: usize| whole || cut < complete;
    let cuts = boundaries(scan, &fence_lines(scan));
    if let Some(&cut) = cuts
        .iter()
        .take_while(|&&cut| cut <= limit)
        .filter(|&&cut| known(cut))
        .last()
    {
        let excerpt = clean_text(&source[..cut]);
        if !excerpt.is_empty() {
            return excerpt;
        }
    }
    // Spans and constructs never cross a block, so the block the budget
    // ends in says which cuts are inside one, if the window holds it.
    let block = cuts
        .iter()
        .find(|&&cut| cut > limit)
        .copied()
        .filter(|&cut| known(cut));
    let inert = uncuttable(&scan[..block.unwrap_or(scan.len())]);
    let inside = |at: usize| {
        let next = inert.partition_point(|range| range.end <= at);
        inert.get(next).is_some_and(|range| range.start < at)
    };
    // Past the window, a span or construct left open may close later: no
    // cut after the first opener the window did not see closed.
    let bound = match block {
        Some(_) => limit,
        None => scan.as_bytes()[..floor(source, limit)]
            .iter()
            .enumerate()
            .position(|(at, &b)| matches!(b, b'`' | b'[') && !covered(&inert, at))
            .unwrap_or(limit),
    };
    let cut = source[..floor(source, bound)]
        .char_indices()
        .rev()
        .find(|&(at, c)| c.is_whitespace() && !inside(at))
        .map_or(0, |(at, _)| at);
    clean_text(&source[..cut])
}

/// Whether an inert range holds `at`, its first byte included.
fn covered(inert: &[std::ops::Range<usize>], at: usize) -> bool {
    let next = inert.partition_point(|range| range.end <= at);
    inert.get(next).is_some_and(|range| range.start <= at)
}

/// The text of the first v1 heading outside a fence, as the reader's
/// contents read it.
fn first_heading(source: &str) -> Option<&str> {
    let mut prose = 0;
    let end = source.len()..source.len();
    for whole in fence_lines(source)
        .into_iter()
        .map(|f| f.whole)
        .chain([end])
    {
        if let Some(text) = v1_heading(source, prose..whole.start) {
            return Some(source[text].trim());
        }
        prose = whole.end;
    }
    None
}

/// Whether a received caption is the opening of the cleaned `source` its
/// file holds: a prefix of it that ends a line, or exactly the excerpt the
/// cut makes. Anything else is an ordinary caption over a document.
pub(crate) fn verify_excerpt(caption: &str, source: &str) -> bool {
    if caption.is_empty() || !source.starts_with(caption) {
        return false;
    }
    let rest = &source[caption.len()..];
    rest.is_empty() || rest.starts_with('\n') || excerpt(source) == caption
}
