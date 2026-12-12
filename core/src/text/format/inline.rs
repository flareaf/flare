//! The runs of one block (docs/guidelines/text.md T5): plain runs split at
//! links for software text, and v1's small inline grammar of code spans,
//! labeled and bare links, `\` escapes and `*`/`_` emphasis and strong.
//! Every position is a byte range of the source; nothing is rewritten.

use std::ops::Range;

use super::Units;
use crate::outcome::TextRun;
use crate::text::links::Occurrence;

/// A closing delimiter looks this far back for its opener, which bounds
/// the work on long runs of unmatched delimiters.
const MAX_OPENERS: usize = 32;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Look {
    code: bool,
    link: Option<u32>,
}

/// What a block's runs are cut from: source bytes drawn as nothing, style
/// changes at a position, and code or link ranges.
#[derive(Default)]
struct Marks {
    hidden: Vec<Range<usize>>,
    toggles: Vec<(usize, i32, i32)>,
    looks: Vec<(Range<usize>, Look)>,
}

/// A run of `*` or `_` still able to open (consumed from `hi` down) or
/// close (consumed from `lo` up).
struct Delimiter {
    mark: u8,
    lo: usize,
    hi: usize,
    open: bool,
    close: bool,
}

/// Software text: its words as written, with only its links marked.
/// `links` are those that lie in `segments`.
pub(super) fn plain(
    links: &[Occurrence<'_>],
    segments: &[Range<usize>],
    units: &mut Units<'_>,
) -> Vec<TextRun> {
    let mut marks = Marks::default();
    for link in links {
        let look = Look {
            code: false,
            link: Some(link.index),
        };
        marks.looks.push((link.bytes.clone(), look));
    }
    emit(segments, marks, units)
}

/// Format v1 text: code spans and links are read first and hold no other
/// syntax; then escapes; then emphasis matched outside them. `spans` and
/// `links` are those that lie in `segments`.
pub(super) fn v1(
    source: &str,
    spans: &[Range<usize>],
    links: &[Occurrence<'_>],
    segments: &[Range<usize>],
    units: &mut Units<'_>,
) -> Vec<TextRun> {
    let mut marks = Marks::default();
    let mut atoms = Vec::with_capacity(spans.len() + links.len());
    for span in spans {
        let ticks = source.as_bytes()[span.clone()]
            .iter()
            .take_while(|&&b| b == b'`')
            .count();
        let inner = (span.start + ticks).min(span.end - ticks)..span.end - ticks;
        marks.hidden.push(span.start..inner.start);
        marks.hidden.push(inner.end..span.end);
        let look = Look {
            code: true,
            link: None,
        };
        marks.looks.push((inner, look));
        atoms.push(span.clone());
    }
    for link in links {
        let look = Look {
            code: false,
            link: Some(link.index),
        };
        let Some(label) = &link.label else {
            marks.looks.push((link.bytes.clone(), look));
            atoms.push(link.bytes.clone());
            continue;
        };
        // `[` before the label; `](address)` after it.
        let whole = label.start.saturating_sub(1)..link.bytes.end + 1;
        marks.hidden.push(whole.start..label.start);
        marks.hidden.push(label.end..whole.end);
        escapes(source, label.clone(), &mut marks.hidden);
        marks.looks.push((label.clone(), look));
        atoms.push(whole);
    }
    atoms.sort_unstable_by_key(|atom| atom.start);
    let delimiters = delimiters(source, segments, &atoms, &mut marks.hidden);
    matched(delimiters, &mut marks);
    emit(segments, marks, units)
}

#[cfg(test)]
thread_local! {
    /// Code spans and links looked at to choose a block's, for the
    /// work-bound test.
    pub(super) static CONSIDERED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn note_considered() {
    #[cfg(test)]
    CONSIDERED.with(|count| count.set(count.get() + 1));
}

/// A backslash before ASCII punctuation is drawn as nothing; the character
/// after it is plain text.
fn escapes(source: &str, range: Range<usize>, hidden: &mut Vec<Range<usize>>) {
    let bytes = source.as_bytes();
    let mut at = range.start;
    while at < range.end {
        if bytes[at] == b'\\' && at + 1 < range.end && bytes[at + 1].is_ascii_punctuation() {
            hidden.push(at..at + 1);
            at += 2;
        } else {
            at += 1;
        }
    }
}

fn delimiters(
    source: &str,
    segments: &[Range<usize>],
    atoms: &[Range<usize>],
    hidden: &mut Vec<Range<usize>>,
) -> Vec<Delimiter> {
    let bytes = source.as_bytes();
    let mut found = Vec::new();
    let mut atom = 0;
    for segment in segments {
        let mut at = segment.start;
        while at < segment.end {
            while atoms.get(atom).is_some_and(|range| range.end <= at) {
                atom += 1;
            }
            if let Some(range) = atoms.get(atom)
                && range.start <= at
            {
                at = range.end;
                continue;
            }
            match bytes[at] {
                b'\\' if at + 1 < segment.end && bytes[at + 1].is_ascii_punctuation() => {
                    hidden.push(at..at + 1);
                    at += 2;
                }
                mark @ (b'*' | b'_') => {
                    let len = bytes[at..segment.end]
                        .iter()
                        .take_while(|&&b| b == mark)
                        .count();
                    let before = source[segment.start..at].chars().next_back();
                    let after = source[at + len..segment.end].chars().next();
                    let left = after.is_some_and(|c| !c.is_whitespace());
                    let right = before.is_some_and(|c| !c.is_whitespace());
                    let word = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
                    let (open, close) = match mark {
                        b'*' => (left, right),
                        _ => (left && !word(before), right && !word(after)),
                    };
                    if len <= 3 && (open || close) {
                        found.push(Delimiter {
                            mark,
                            lo: at,
                            hi: at + len,
                            open,
                            close,
                        });
                    }
                    at += len;
                }
                _ => at += 1,
            }
        }
    }
    found
}

/// Pairs closers with the nearest open run of the same mark: two of each
/// make strong, one emphasis. Unmatched marks stay text.
fn matched(mut delimiters: Vec<Delimiter>, marks: &mut Marks) {
    let mut openers: Vec<usize> = Vec::new();
    for index in 0..delimiters.len() {
        while delimiters[index].close && delimiters[index].lo < delimiters[index].hi {
            let mark = delimiters[index].mark;
            let Some(back) = openers
                .iter()
                .rev()
                .take(MAX_OPENERS)
                .position(|&opener| delimiters[opener].mark == mark)
            else {
                break;
            };
            let slot = openers.len() - 1 - back;
            let opener = openers[slot];
            let both = |d: &Delimiter| d.hi - d.lo >= 2;
            let take = if both(&delimiters[opener]) && both(&delimiters[index]) {
                2
            } else {
                1
            };
            let (strong, emphasis) = if take == 2 { (1, 0) } else { (0, 1) };
            let open = delimiters[opener].hi - take..delimiters[opener].hi;
            let close = delimiters[index].lo..delimiters[index].lo + take;
            delimiters[opener].hi -= take;
            delimiters[index].lo += take;
            marks.toggles.push((open.end, strong, emphasis));
            marks.toggles.push((close.start, -strong, -emphasis));
            marks.hidden.push(open);
            marks.hidden.push(close);
            openers.truncate(slot + 1);
            if delimiters[opener].lo == delimiters[opener].hi {
                openers.pop();
            }
        }
        if delimiters[index].open && delimiters[index].lo < delimiters[index].hi {
            openers.push(index);
        }
    }
}

/// Cuts the segments at every mark and draws each visible piece once, in
/// source order, joining neighbours that look the same.
fn emit(segments: &[Range<usize>], mut marks: Marks, units: &mut Units<'_>) -> Vec<TextRun> {
    marks.hidden.sort_unstable_by_key(|range| range.start);
    marks.toggles.sort_unstable_by_key(|toggle| toggle.0);
    marks.looks.sort_unstable_by_key(|look| look.0.start);
    let mut cuts: Vec<usize> = Vec::new();
    cuts.extend(
        marks
            .hidden
            .iter()
            .flat_map(|range| [range.start, range.end]),
    );
    cuts.extend(marks.toggles.iter().map(|toggle| toggle.0));
    cuts.extend(
        marks
            .looks
            .iter()
            .flat_map(|look| [look.0.start, look.0.end]),
    );
    cuts.sort_unstable();
    cuts.dedup();
    let (mut strong, mut emphasis) = (0, 0);
    let (mut toggle, mut hide, mut look) = (0, 0, 0);
    let mut runs: Vec<TextRun> = Vec::new();
    let mut last: Option<(usize, Look, bool, bool)> = None;
    for segment in segments {
        let mut start = segment.start;
        let from = cuts.partition_point(|&cut| cut <= start);
        let ends = cuts[from..]
            .iter()
            .copied()
            .take_while(|&cut| cut < segment.end)
            .chain(std::iter::once(segment.end));
        for end in ends {
            if end <= start {
                continue;
            }
            while let Some(&(_, add_strong, add_emphasis)) =
                marks.toggles.get(toggle).filter(|toggle| toggle.0 <= start)
            {
                strong += add_strong;
                emphasis += add_emphasis;
                toggle += 1;
            }
            while marks
                .hidden
                .get(hide)
                .is_some_and(|range| range.end <= start)
            {
                hide += 1;
            }
            while marks
                .looks
                .get(look)
                .is_some_and(|look| look.0.end <= start)
            {
                look += 1;
            }
            let hidden = marks
                .hidden
                .get(hide)
                .is_some_and(|range| range.start <= start);
            if !hidden {
                let current = marks
                    .looks
                    .get(look)
                    .filter(|look| look.0.start <= start)
                    .map_or_else(Look::default, |look| look.1);
                let attrs = (current, strong > 0, emphasis > 0);
                let joins = last.is_some_and(|(at, look, bold, italic)| {
                    at == start && (look, bold, italic) == attrs
                });
                if joins && let Some(run) = runs.last_mut() {
                    run.end = units.at(end);
                } else {
                    runs.push(TextRun {
                        start: units.at(start),
                        end: units.at(end),
                        strong: attrs.1,
                        emphasis: attrs.2,
                        code: current.code,
                        link: current.link,
                    });
                }
                last = Some((end, attrs.0, attrs.1, attrs.2));
            }
            start = end;
        }
    }
    runs
}
