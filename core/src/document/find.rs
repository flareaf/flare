//! Find in a document: full Unicode case folding (`fold.rs`), matched page
//! by page on whole characters and reported in each page's UTF-16 units
//! (docs/guidelines/text.md T6). Linear in the source: Knuth–Morris–Pratt
//! over the folded characters, each fold streamed, never collected.

use super::MAX_HITS;
use super::fold::fold;
use super::pages::Page;

/// One hit of a find, in its page's UTF-16 units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Hit {
    pub page: u32,
    pub start: u32,
    pub end: u32,
}

/// Every case-folded occurrence of `query`, page by page, not overlapping,
/// each starting and ending on whole characters, at most [`MAX_HITS`];
/// `true` when there were more.
pub(crate) fn find(source: &str, pages: &[Page], query: &str) -> (Vec<Hit>, bool) {
    find_texts(pages.iter().map(|page| &source[page.range.clone()]), query)
}

/// [`find`] over pages that each hold their own text (a DOCX's, T7).
pub(crate) fn find_texts<'a>(
    pages: impl Iterator<Item = &'a str>,
    query: &str,
) -> (Vec<Hit>, bool) {
    let needle: Vec<char> = query.chars().flat_map(fold).collect();
    let mut hits = Vec::new();
    if needle.is_empty() {
        return (hits, false);
    }
    let table = prefixes(&needle);
    // Each folded character, with its source character's UTF-16 range and
    // whether it begins and ends that character's folding; one buffer for
    // every page.
    let mut folded: Vec<(char, u32, u32, bool, bool)> = Vec::new();
    for (number, page) in pages.enumerate() {
        folded.clear();
        let mut unit = 0u32;
        for c in page.chars() {
            let next = unit + c.len_utf16() as u32;
            let mut lower = fold(c).peekable();
            let mut first = true;
            while let Some(l) = lower.next() {
                folded.push((l, unit, next, first, lower.peek().is_none()));
                first = false;
            }
            unit = next;
        }
        let mut matched = 0;
        for (at, &(c, _, end, _, last)) in folded.iter().enumerate() {
            while matched > 0 && needle[matched] != c {
                matched = table[matched - 1];
            }
            if needle[matched] == c {
                matched += 1;
            }
            if matched < needle.len() {
                continue;
            }
            let (_, start, _, first, _) = folded[at + 1 - needle.len()];
            if first && last {
                if hits.len() == MAX_HITS {
                    return (hits, true);
                }
                hits.push(Hit {
                    page: number as u32,
                    start,
                    end,
                });
                matched = 0;
            } else {
                matched = table[matched - 1];
            }
        }
    }
    (hits, false)
}

/// The Knuth–Morris–Pratt failure table: for each prefix, the length of
/// its longest proper prefix that is also its suffix.
fn prefixes(needle: &[char]) -> Vec<usize> {
    let mut table = vec![0; needle.len()];
    let mut length = 0;
    for at in 1..needle.len() {
        while length > 0 && needle[at] != needle[length] {
            length = table[length - 1];
        }
        if needle[at] == needle[length] {
            length += 1;
        }
        table[at] = length;
    }
    table
}
