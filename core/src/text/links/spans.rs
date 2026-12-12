//! Inline code spans: a backtick run opens one that the next run of the same
//! length closes, as the app's renderers draw them (docs/guidelines/text.md
//! T4, T5). Linear in the segment: every maximal run is listed once by its
//! length, and each length's cursor only moves forward, so a text of many
//! unmatched runs never rescans what follows them (text.md T6: a received
//! long form's excerpt is checked before anyone opens it).

use std::collections::HashMap;
use std::ops::Range;

/// The spans of one segment, with their backticks, in order.
pub(super) fn inline_code(source: &str, prose: Range<usize>, code: &mut Vec<Range<usize>>) {
    let bytes = source.as_bytes();
    let Some(first) = bytes[prose.clone()].iter().position(|&b| b == b'`') else {
        return;
    };
    // Every maximal run after the first backtick, by length, in order. A
    // closer is a maximal run whatever stands before it.
    let mut runs: HashMap<usize, (Vec<usize>, usize)> = HashMap::new();
    let mut at = prose.start + first;
    while at < prose.end {
        note_scan();
        if bytes[at] == b'`' {
            let length = run(bytes, at, prose.end);
            runs.entry(length).or_default().0.push(at);
            at += length;
        } else {
            at += 1;
        }
    }
    let mut at = prose.start;
    while at < prose.end {
        note_scan();
        if bytes[at] == b'\\' {
            at += 2;
            continue;
        }
        if bytes[at] != b'`' {
            at += 1;
            continue;
        }
        // An opener ends where a maximal run ends, so its closer is the
        // first run of its length that starts after it.
        let open = run(bytes, at, prose.end);
        let after = at + open;
        let close = runs.get_mut(&open).and_then(|(starts, next)| {
            while starts.get(*next).is_some_and(|&start| start < after) {
                note_scan();
                *next += 1;
            }
            starts.get(*next).copied()
        });
        match close {
            Some(start) => {
                code.push(at..start + open);
                at = start + open;
            }
            None => at = after,
        }
    }
}

fn run(bytes: &[u8], at: usize, end: usize) -> usize {
    bytes[at..end].iter().take_while(|&&b| b == b'`').count()
}

#[cfg(test)]
thread_local! {
    /// Steps the span scan took, for the linear-work test.
    pub(crate) static SPAN_STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn note_scan() {
    #[cfg(test)]
    SPAN_STEPS.with(|count| count.set(count.get() + 1));
}
