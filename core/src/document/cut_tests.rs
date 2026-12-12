//! Where a document may be cut, as the v1 grammar reads it, and how full
//! each forced page is (docs/guidelines/text.md T5, T6).

#![allow(clippy::unwrap_used, clippy::panic)]

use super::long_form::excerpt;
use super::pages::{boundaries, paginate, project};
use super::{EXCERPT_MAX_BYTES, PAGE_MAX_BYTES};
use crate::text::links::fence_lines;

#[test]
fn v1_grammar_decides_every_cut() {
    // A line of `# ` alone is paragraph text in v1, not a heading: no page
    // starts there, so the backtick span across it is never split open.
    let mut source = "lorem ipsum dolor\n".repeat(400);
    let false_heading = source.len() + "`start\n".len();
    source.push_str("`start\n# \nhttps://evil.example/x end`\n");
    source.push_str(&"more text\n".repeat(200));
    assert!(!boundaries(&source, &fence_lines(&source)).contains(&false_heading));
    let pages = paginate(&source).unwrap();
    assert!(pages.len() > 1);
    for page in &pages {
        let drawn = project(&source, page);
        assert!(
            drawn
                .links
                .iter()
                .all(|link| !link.destination.contains("evil"))
        );
    }

    // The excerpt never cuts inside a `[label](…)` construct, which would
    // leave the address inside it bare and clickable.
    let construct = format!(
        "{}[see this](not a link https://evil.example/x and more) {}",
        "word ".repeat(400),
        "tail ".repeat(400)
    );
    let cut = excerpt(&construct);
    assert!(!cut.is_empty() && !cut.contains("evil"), "{cut:?}");
    assert!(construct.starts_with(&cut));
    let caption = crate::text::format::project(&cut, crate::outcome::TextMode::V1);
    assert!(caption.links.is_empty());

    // A complete code span at the start is no reason to refuse.
    let spanned = format!("`flare` {}", "word ".repeat(1000));
    let cut = excerpt(&spanned);
    assert!(cut.starts_with("`flare` word"), "{cut:?}");
    assert!(cut.len() <= EXCERPT_MAX_BYTES);
}

#[test]
fn a_long_line_fills_every_page() {
    let line = "a".repeat(5 * PAGE_MAX_BYTES + 100);
    let pages = paginate(&line).unwrap();
    let sizes: Vec<usize> = pages.iter().map(|page| page.range.len()).collect();
    assert_eq!(
        sizes,
        [
            PAGE_MAX_BYTES,
            PAGE_MAX_BYTES,
            PAGE_MAX_BYTES,
            PAGE_MAX_BYTES,
            PAGE_MAX_BYTES,
            100
        ]
    );
    // So does one whose page ends inside a short cluster.
    let accented = "e\u{301}".repeat(PAGE_MAX_BYTES + 1000);
    let pages = paginate(&accented).unwrap();
    for page in &pages[..pages.len() - 1] {
        assert!(
            page.range.len() > PAGE_MAX_BYTES - 3,
            "{}",
            page.range.len()
        );
    }
}

/// 258 pages in about 706 KB: each prose line, then a fence whose body is
/// cut at its first line, makes three pages (text.md T6).
fn page_cap_fixture() -> String {
    let mut text = String::new();
    for _ in 0..86 {
        text.push_str("A short line of prose.\n\n```\nabcde\n");
        text.push_str(&"c".repeat(8189));
        text.push_str("\n```\n\n");
    }
    text
}

#[test]
fn past_the_page_cap_is_too_large() {
    let text = page_cap_fixture();
    assert!(text.len() < super::LONG_FORM_MAX_BYTES);
    assert!(paginate(&text).is_none());
}

#[test]
fn checking_an_excerpt_reads_only_near_its_cut() {
    // One paragraph of about 1 MiB of backtick runs no run closes: a
    // received caption that ends mid-line is checked by cutting again.
    let mut source = String::from("Intro words of a claimed opening ");
    let mut n = 1;
    while source.len() < super::LONG_FORM_MAX_BYTES - 2000 {
        source.push_str(&"`".repeat(n % 1400 + 1));
        source.push_str(" x ");
        n += 1;
    }
    crate::text::links::SPAN_STEPS.with(|count| count.set(0));
    let caption = excerpt(&source);
    assert!(super::long_form::verify_excerpt(&caption, &source));
    let steps = crate::text::links::SPAN_STEPS.with(std::cell::Cell::get);
    assert!(steps <= 8 * (EXCERPT_MAX_BYTES + 8192), "{steps} steps");
    // Nothing past the window is known: no cut follows a run left open.
    assert_eq!(caption, "Intro words of a claimed opening");
}

#[test]
fn the_name_is_the_heading_the_reader_shows_first() {
    // A line with a line separator in it is prose in v1, not a heading.
    let source = format!(
        "# Not\u{2028}a heading\n\n# Real title\n\n{}",
        "Words of the body. ".repeat(600)
    );
    let form = super::long_form::prepare(&source).unwrap();
    assert_eq!(form.title.as_deref(), Some("Real title"));
    assert_eq!(form.name, "Real title.md");
}
