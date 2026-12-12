//! The blocks of prose between fences, as the software renderer and v1 read
//! its lines (docs/guidelines/text.md T5). The projector draws these blocks
//! and the scanner finds v1 code spans inside them, so a backtick pair never
//! spans a blank line or two blocks in either.

use std::ops::Range;

/// A block of runs: each range is source the block draws inline.
pub(in crate::text) enum Inline {
    Heading(u8, Range<usize>),
    Paragraph(Range<usize>),
    /// The quoted text of each line.
    Quote(Vec<Range<usize>>),
    /// Ordered or not, and each item's number and text.
    List(bool, Vec<(Option<u32>, Range<usize>)>),
}

impl Inline {
    /// The source ranges whose inline syntax is read alone: a paragraph's
    /// lines together, a heading, each quoted line and each item.
    pub(in crate::text) fn each_segment(&self, mut each: impl FnMut(Range<usize>)) {
        match self {
            Inline::Heading(_, range) | Inline::Paragraph(range) => each(range.clone()),
            Inline::Quote(lines) => lines.iter().cloned().for_each(each),
            Inline::List(_, items) => items.iter().for_each(|(_, range)| each(range.clone())),
        }
    }
}

/// A line, as the software renderer and v1 read it.
enum Line {
    Heading(u8, Range<usize>),
    Item(Option<u32>, Range<usize>),
    Quote(Range<usize>),
    Blank,
    Plain,
}

/// Hands each block of the fence-free, line-aligned `prose` to `each`, in
/// source order; stops at the first `None`.
pub(in crate::text) fn group(
    source: &str,
    prose: Range<usize>,
    v1: bool,
    mut each: impl FnMut(Inline) -> Option<()>,
) -> Option<()> {
    let mut open: Option<Inline> = None;
    let mut at = prose.start;
    for line in source[prose].split_inclusive('\n') {
        let start = at;
        at += line.len();
        let body = start..start + line.trim_end_matches('\n').len();
        open = match (classify(source, body.clone(), v1), open) {
            (Line::Blank, open) => {
                open.map_or(Some(()), &mut each)?;
                None
            }
            (Line::Plain, Some(Inline::Paragraph(range))) => {
                Some(Inline::Paragraph(range.start..body.end))
            }
            (Line::Quote(range), Some(Inline::Quote(mut lines))) => {
                lines.push(range);
                Some(Inline::Quote(lines))
            }
            (Line::Item(number, range), Some(Inline::List(ordered, mut items)))
                if ordered == number.is_some() =>
            {
                items.push((number, range));
                Some(Inline::List(ordered, items))
            }
            (line, open) => {
                open.map_or(Some(()), &mut each)?;
                match line {
                    Line::Heading(level, range) => {
                        each(Inline::Heading(level, range))?;
                        None
                    }
                    Line::Item(number, range) => {
                        Some(Inline::List(number.is_some(), vec![(number, range)]))
                    }
                    Line::Quote(range) => Some(Inline::Quote(vec![range])),
                    Line::Blank => None,
                    Line::Plain => Some(Inline::Paragraph(body)),
                }
            }
        };
    }
    open.map_or(Some(()), each)
}

/// Where each v1 block of the fence-free, line-aligned `prose` starts: the
/// start of its first line, ascending. A document is paged only here, so no
/// page cuts a block, a code span or a link (T5, T6).
pub(crate) fn block_starts(source: &str, prose: Range<usize>, mut each: impl FnMut(usize)) {
    let _ = group(source, prose, true, |block| {
        let first = match &block {
            Inline::Heading(_, range) | Inline::Paragraph(range) => range.start,
            Inline::Quote(lines) => lines.first()?.start,
            Inline::List(_, items) => items.first()?.1.start,
        };
        each(source[..first].rfind('\n').map_or(0, |line| line + 1));
        Some(())
    });
}

fn classify(source: &str, body: Range<usize>, v1: bool) -> Line {
    let text = &source[body.clone()];
    if v1 && text.trim().is_empty() {
        return Line::Blank;
    }
    let indent = text.len() - text.trim_start_matches(' ').len();
    if indent > 3 {
        return Line::Plain;
    }
    let rest = &text[indent..];
    let at = body.start + indent;
    let hashes = rest.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes)
        && let Some(range) = content(source, at + hashes..body.end)
    {
        return Line::Heading(hashes as u8, range);
    }
    if rest.starts_with(['-', '+', '*'])
        && let Some(range) = content(source, at + 1..body.end)
    {
        return Line::Item(None, range);
    }
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=9).contains(&digits)
        && rest[digits..].starts_with('.')
        && let Some(range) = content(source, at + digits + 1..body.end)
        && let Ok(number) = rest[..digits].parse()
    {
        return Line::Item(Some(number), range);
    }
    if v1 && rest.starts_with('>') {
        let quoted = at + 1 + usize::from(rest[1..].starts_with(' '));
        return Line::Quote(quoted..body.end);
    }
    Line::Plain
}

/// What follows a block marker: at least one space or tab, then the rest of
/// the line, as the software renderer's `[ \t]+(.+)$` matches it (a line of
/// only blanks keeps its last one; a line terminator other than LF ends no
/// match).
fn content(source: &str, after: Range<usize>) -> Option<Range<usize>> {
    let rest = &source[after.clone()];
    let blanks = rest
        .bytes()
        .take_while(|b| matches!(b, b' ' | b'\t'))
        .count();
    if blanks == 0 || rest.len() < 2 || rest.contains(['\r', '\u{2028}', '\u{2029}']) {
        return None;
    }
    let skip = if blanks == rest.len() {
        blanks - 1
    } else {
        blanks
    };
    Some(after.start + skip..after.end)
}

/// The first v1 heading with text in the fence-free `prose`: its text's
/// range, as the reader's contents read it, so a long form's name and title
/// are the heading its reader shows first (T6).
pub(crate) fn first_heading(source: &str, prose: Range<usize>) -> Option<Range<usize>> {
    let mut found = None;
    let _ = group(source, prose, true, |block| match block {
        Inline::Heading(_, range) if !source[range.clone()].trim().is_empty() => {
            found = Some(range);
            None
        }
        _ => Some(()),
    });
    found
}
