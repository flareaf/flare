//! What is code in a message, and so inert: fenced blocks and backtick spans
//! as the app's renderers draw them, and label/link constructs: escaped ones
//! are literal, and in v1 text an unescaped one is a labeled link
//! (docs/guidelines/text.md T4, T5).

use std::ops::Range;

use super::Syntax;

/// A fenced block: `whole` from its opening fence line through its closing
/// one (or the end of the text), `body` the lines between, without the line
/// feed before the closing fence, and `info` what follows the opening
/// marker on its line (the language tag, if any).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::text) struct Fence {
    pub whole: Range<usize>,
    pub body: Range<usize>,
    pub info: Range<usize>,
}

/// A `[label](destination)` construct on one line. `destination` is set
/// only for an unescaped construct in v1 text; anything else is literal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::text) struct Construct {
    pub whole: Range<usize>,
    pub label: Range<usize>,
    pub destination: Option<Range<usize>>,
}

/// Everything the scanner and the formatter treat as code or construct, in
/// source order.
#[derive(Debug, Default)]
pub(in crate::text) struct Code {
    pub fences: Vec<Fence>,
    /// Inline spans with their backticks.
    pub spans: Vec<Range<usize>>,
    pub constructs: Vec<Construct>,
}

impl Code {
    /// Byte ranges no bare link may touch, merged, in source order.
    pub(in crate::text) fn inert(&self) -> Vec<Range<usize>> {
        merged(
            self.fences
                .iter()
                .map(|fence| fence.whole.clone())
                .chain(self.spans.iter().cloned())
                .chain(self.constructs.iter().map(|c| c.whole.clone()))
                .collect(),
        )
    }

    /// Fences and inline spans alone, merged, in source order: what a
    /// labeled link may not touch.
    pub(in crate::text) fn code_only(&self) -> Vec<Range<usize>> {
        merged(
            self.fences
                .iter()
                .map(|fence| fence.whole.clone())
                .chain(self.spans.iter().cloned())
                .collect(),
        )
    }
}

/// Byte ranges that are inert: fenced blocks with their fence lines, inline
/// spans with their backticks and literal or labeled constructs. Escaped
/// backticks open nothing. Merged, so they never overlap.
#[cfg(test)]
pub(super) fn ranges(source: &str, syntax: Syntax) -> Vec<Range<usize>> {
    scan(source, syntax).inert()
}

/// One pass over `source` for its code and constructs.
pub(in crate::text) fn scan(source: &str, syntax: Syntax) -> Code {
    let mut code = Code::default();
    let fences = fences_between(source, syntax, |prose| {
        prose_code(source, prose, syntax, &mut code);
    });
    code.fences = fences;
    code.spans.sort_unstable_by_key(|range| range.start);
    code
}

/// A v1 fence as a document's pages see it (text.md T6): its whole lines,
/// the lines between its fence lines and its language.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FenceLines {
    pub whole: Range<usize>,
    pub body: Range<usize>,
    pub language: Option<String>,
}

/// The fences of v1 `source` exactly as [`scan`] finds them, without
/// reading the prose between them: one linear pass over the lines.
pub(crate) fn fence_lines(source: &str) -> Vec<FenceLines> {
    fences_between(source, Syntax::V1, |_| {})
        .into_iter()
        .map(|fence| FenceLines {
            language: language(&source[fence.info.clone()]),
            whole: fence.whole,
            body: fence.body,
        })
        .collect()
}

/// Where a cut of v1 prose would change what it draws: each inline code
/// span with its backticks and each `[label](…)` construct, merged, in
/// source order. A document's excerpt is never cut strictly inside one, so
/// it makes no link and opens no code the whole text does not (text.md T6).
pub(crate) fn uncuttable(source: &str) -> Vec<Range<usize>> {
    let code = scan(source, Syntax::V1);
    merged(
        code.spans
            .into_iter()
            .chain(code.constructs.into_iter().map(|construct| construct.whole))
            .collect(),
    )
}

/// The fences of `source`, in order, handing each stretch of prose before,
/// between and after them to `prose`.
fn fences_between(
    source: &str,
    syntax: Syntax,
    mut prose_at: impl FnMut(Range<usize>),
) -> Vec<Fence> {
    let mut fences = Vec::new();
    let mut fence: Option<(u8, usize, usize, usize, Range<usize>)> = None;
    let mut prose = 0;
    let mut at = 0;
    for line in source.split_inclusive('\n') {
        let end = at + line.len();
        let bare = line.trim_end_matches('\n');
        let marker = fence_marker(bare, syntax);
        match (&fence, marker) {
            (Some((kind, len, start, body, info)), Some((mark, count, close)))
                if mark == *kind && count >= *len && trim(close).is_empty() =>
            {
                fences.push(Fence {
                    whole: *start..end,
                    body: *body..at.saturating_sub(1).max(*body),
                    info: info.clone(),
                });
                fence = None;
                prose = end;
            }
            (Some(_), _) => {}
            (None, Some((mark, count, info))) if opens(syntax, mark, info) => {
                prose_at(prose..at);
                let info = at + bare.len() - info.len()..at + bare.len();
                fence = Some((mark, count, at, end, info));
            }
            (None, _) => {}
        }
        at = end;
    }
    match fence {
        Some((_, _, start, body, info)) => fences.push(Fence {
            whole: start..source.len(),
            body: body..source.len(),
            info,
        }),
        None => prose_at(prose..source.len()),
    }
    fences
}

/// The language a fence's `info` names: its first word, ASCII lower-cased,
/// when that is 1 to 32 bytes of `a-z`, `0-9`, `_`, `+`, `.` and `-`; else
/// none, and the block is drawn plain.
pub(in crate::text) fn language(info: &str) -> Option<String> {
    let word = trim(info).split(char::is_whitespace).next()?;
    let word = word.to_ascii_lowercase();
    let named = (1..=32).contains(&word.len())
        && word.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'+' | b'.' | b'-')
        });
    named.then_some(word)
}

fn merged(mut code: Vec<Range<usize>>) -> Vec<Range<usize>> {
    code.sort_unstable_by_key(|range| range.start);
    code.dedup_by(|next, kept| {
        let joins = next.start <= kept.end;
        if joins {
            kept.end = kept.end.max(next.end);
        }
        joins
    });
    code
}

fn opens(syntax: Syntax, mark: u8, info: &str) -> bool {
    let info = trim(info);
    match syntax {
        Syntax::Literal => mark != b'`' || !info.contains('`'),
        Syntax::Software | Syntax::V1 => info
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'+' | b'-')),
    }
}

/// JavaScript's `trim`, which the software renderer uses: Unicode white
/// space and line terminators, and U+FEFF.
fn trim(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || c == '\u{FEFF}')
}

/// A fence line: up to three spaces, then three or more of one marker. The
/// software renderer's `(.*)$` matches no line terminator after the marker,
/// so for software and v1 text a CR, U+2028 or U+2029 there makes no fence.
fn fence_marker(line: &str, syntax: Syntax) -> Option<(u8, usize, &str)> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    if indent > 3 {
        return None;
    }
    let rest = &line[indent..];
    let mark = *rest
        .as_bytes()
        .first()
        .filter(|b| matches!(b, b'`' | b'~'))?;
    let count = rest.bytes().take_while(|&b| b == mark).count();
    let info = &rest[count..];
    if syntax != Syntax::Literal && info.contains(['\r', '\u{2028}', '\u{2029}']) {
        return None;
    }
    (count >= 3).then_some((mark, count, info))
}

/// Code spans and constructs of the prose between two fences. In v1 text a
/// span stays inside one block's segment, as the projector reads it
/// (`format::blocks`), so a backtick pair never spans a blank line or two
/// blocks.
fn prose_code(source: &str, prose: Range<usize>, syntax: Syntax, code: &mut Code) {
    if syntax == Syntax::V1 {
        crate::text::format::blocks::group(source, prose.clone(), true, |block| {
            block.each_segment(|segment| {
                super::spans::inline_code(source, segment, &mut code.spans);
            });
            Some(())
        });
    } else {
        super::spans::inline_code(source, prose.clone(), &mut code.spans);
    }
    constructs(source, prose, syntax, &mut code.constructs);
}

/// Whether the byte at `at` is escaped: an odd run of backslashes, none
/// before `floor`, stands just before it. `\\[` is a backslash and an
/// open bracket, as the projector draws it.
fn escaped(bytes: &[u8], floor: usize, at: usize) -> bool {
    bytes[floor..at]
        .iter()
        .rev()
        .take_while(|&&b| b == b'\\')
        .count()
        % 2
        == 1
}

/// A `[label](destination)` construct with any of its markers escaped, or
/// in v1 text with a blank label, is literal text, and nothing inside it is
/// a link. In v1 text any other one is a labeled link candidate; in literal
/// and software text it is prose.
///
/// Literal and software text pair brackets as the app's renderers always
/// have (task 05): one backslash escapes the marker after it, and a closing
/// bracket matches the nearest opener still open, escaped or not, so brackets
/// nested in a label balance and an escaped construct stays inert. In v1 an
/// escaped bracket inside a label is text, as the projector draws it:
/// backslashes pair (`\\[` is not escaped), a closing bracket matches the
/// nearest unescaped opener still open, and only when none is open does an
/// escaped one bound a literal construct. Links never nest; the
/// destination's closing marker balances parentheses inside it. Each line
/// is walked once.
fn constructs(source: &str, prose: Range<usize>, syntax: Syntax, found: &mut Vec<Construct>) {
    let bytes = source.as_bytes();
    let v1 = syntax == Syntax::V1;
    // Open brackets: unescaped ones (every one outside v1), and in v1 the
    // escaped ones that can only bound a literal construct.
    let (mut plain, mut marked_openers) = (Vec::new(), Vec::new());
    let mut line_start = prose.start;
    for line in source[prose.clone()].split_inclusive('\n') {
        let line_end = line_start + line.len();
        let escaped = |at: usize| {
            if v1 {
                escaped(bytes, line_start, at)
            } else {
                at > line_start && bytes[at - 1] == b'\\'
            }
        };
        plain.clear();
        marked_openers.clear();
        let mut closed: Option<(usize, usize)> = None;
        let mut depth = 0usize;
        for at in line_start..line_end {
            note_scan();
            match (bytes[at], closed) {
                (b'[', None) if v1 && escaped(at) => marked_openers.push(at),
                (b'[', None) => plain.push(at),
                (b']', None) => {
                    let next = if bytes.get(at + 1) == Some(&b'\\') {
                        at + 2
                    } else {
                        at + 1
                    };
                    let followed = next < line_end && bytes[next] == b'(';
                    if v1 && !followed && escaped(at) {
                        // An escaped bracket in a v1 label is text.
                        continue;
                    }
                    let open = match plain.pop() {
                        Some(open) => {
                            while marked_openers.last().is_some_and(|&inner| inner > open) {
                                marked_openers.pop();
                            }
                            open
                        }
                        None if followed => match marked_openers.pop() {
                            Some(open) => open,
                            None => continue,
                        },
                        None => continue,
                    };
                    if followed {
                        closed = Some((open, at));
                    }
                }
                (b'(', Some(_)) => depth += 1,
                (b')', Some((open, close))) => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        let paren = bytes[close + 1] == b'\\';
                        let marked = escaped(open) || escaped(close) || paren || escaped(at);
                        // A blank label would draw nothing where the link is.
                        let blank = source[open + 1..close].trim().is_empty();
                        if marked || syntax == Syntax::V1 {
                            found.push(Construct {
                                whole: if escaped(open) { open - 1 } else { open }..at + 1,
                                label: open + 1..close,
                                destination: (!marked && !blank).then_some(close + 2..at),
                            });
                        }
                        plain.clear();
                        marked_openers.clear();
                        closed = None;
                    }
                }
                _ => {}
            }
        }
        line_start = line_end;
    }
}

#[cfg(test)]
thread_local! {
    /// Bytes `constructs` examined, for the linear-work test.
    pub(super) static SCANNED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn note_scan() {
    #[cfg(test)]
    SCANNED.with(|count| count.set(count.get() + 1));
}
