//! The excerpt, the page cut, the bomb, the contents and find
//! (docs/guidelines/text.md T6; docs/guidelines/envelopes.md E10).

#![allow(clippy::unwrap_used, clippy::panic)]

use std::time::Instant;

use super::find::find;
use super::long_form::{Refusal, excerpt, prepare, verify_excerpt};
use super::pages::{outline, paginate, project};
use super::{EXCERPT_MAX_BYTES, EXCERPT_MAX_LINES, Kind, MAX_PAGES, PAGE_MAX_BYTES};
use crate::outcome::TextBlock;
use crate::text::MAX_TEXT_BYTES;
use crate::text::format::{MAX_BLOCKS, MAX_RUNS};
use crate::text::links::MAX_LINKS;

fn paragraphs(count: usize) -> String {
    let mut source = String::from("# A long spec\n\n");
    for n in 0..count {
        source.push_str(&format!(
            "Paragraph {n} says something about the design and why it holds.\n\
             It runs over a second line too.\n\n"
        ));
    }
    source
}

fn units(text: &str, start: u32, end: u32) -> String {
    let all: Vec<u16> = text.encode_utf16().collect();
    String::from_utf16_lossy(&all[start as usize..end as usize])
}

fn runs(blocks: &[TextBlock]) -> usize {
    blocks
        .iter()
        .map(|block| match block {
            TextBlock::Paragraph { runs }
            | TextBlock::Heading { runs, .. }
            | TextBlock::Quote { runs } => runs.len(),
            TextBlock::List { items, .. } => items.iter().map(|item| item.runs.len()).sum(),
            TextBlock::Code { .. }
            | TextBlock::Table { .. }
            | TextBlock::Image { .. }
            | TextBlock::Omitted { .. } => 0,
        })
        .sum()
}

/// Every page is a window of the source within the page bound, in order,
/// and each projects within T4 and T5.
fn check_pages(source: &str) -> usize {
    let pages = paginate(source).unwrap_or_default();
    let mut end = 0;
    for page in &pages {
        assert!(page.range.start >= end, "pages run forward");
        assert!(page.range.end > page.range.start, "no empty page");
        assert!(page.range.end - page.range.start <= PAGE_MAX_BYTES);
        let projected = project(source, page);
        assert!(projected.blocks.len() <= MAX_BLOCKS);
        assert!(runs(&projected.blocks) <= MAX_RUNS);
        assert!(projected.links.len() <= MAX_LINKS);
        end = page.range.end;
    }
    pages.len()
}

#[test]
fn excerpt_ends_at_a_block_boundary() {
    let source = paragraphs(400);
    let form = prepare(&source)
        .map_err(|_| "a long form")
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(form.name, "A long spec.md");
    assert_eq!(form.title.as_deref(), Some("A long spec"));
    assert!(form.excerpt.len() <= EXCERPT_MAX_BYTES);
    assert!(form.excerpt.lines().count() <= EXCERPT_MAX_LINES);
    assert!(form.source.starts_with(&form.excerpt));
    // The next block starts after the blank line the cut kept off.
    assert!(form.source[form.excerpt.len()..].starts_with("\n\nParagraph"));
    assert!(verify_excerpt(&form.excerpt, &form.source));
    assert!(form.pages > 1);

    // A fence open across the budget is never cut inside.
    let mut fenced = String::from("Opening words.\n\n```rust\n");
    for n in 0..200 {
        fenced.push_str(&format!("let x{n} = {n};\n"));
    }
    fenced.push_str("```\n\n");
    fenced.push_str(&paragraphs(200));
    let cut = excerpt(&fenced);
    assert_eq!(cut, "Opening words.");
}

#[test]
fn excerpt_falls_back_to_line_then_grapheme() {
    // One paragraph of short lines: no block starts within the budget.
    let lines: String = (0..400)
        .map(|n| format!("line {n:04} of a run\n"))
        .collect();
    let cut = excerpt(&lines);
    assert_eq!(cut.lines().count(), EXCERPT_MAX_LINES);
    assert!(lines.starts_with(&cut));
    assert!(verify_excerpt(&cut, &lines));

    // One line with no whitespace in the budget: no safe opening at all.
    let line = "e\u{301}".repeat(5000);
    let cut = excerpt(&line);
    assert!(cut.is_empty(), "never a cut inside a word");
    assert_eq!(
        prepare(&format!("{line} more")).map(|form| form.excerpt),
        Err(Refusal::NoExcerpt)
    );
    let line = format!("{} {}", "e\u{301}".repeat(500), "word ".repeat(3000));
    let cut = excerpt(&line);
    assert!(!cut.is_empty() && cut.len() <= EXCERPT_MAX_BYTES);
    assert!(line[cut.len()..].starts_with(' '), "ends at whitespace");
    assert!(verify_excerpt(&cut, &line));

    // A caption that is no opening of the file is an ordinary caption.
    assert!(!verify_excerpt("Something else", &line));
    assert!(!verify_excerpt("e\u{301}e", &line));
    assert!(!verify_excerpt("", &line));
}

#[test]
fn refusals_name_their_reason() {
    assert_eq!(prepare(" \n\t"), Err(Refusal::Empty));
    assert_eq!(prepare("short"), Err(Refusal::NotLong));
    assert_eq!(prepare(&"a".repeat(MAX_TEXT_BYTES)), Err(Refusal::NotLong));
    let huge = "word ".repeat(super::LONG_FORM_MAX_BYTES / 5 + 1);
    assert!(matches!(prepare(&huge), Err(Refusal::TooLong { .. })));
    assert!(prepare(&paragraphs(200)).is_ok());
    let untitled = "x\n\n".repeat(4000);
    assert_eq!(
        prepare(&untitled).map(|form| form.name),
        Ok("Document.md".into())
    );
}

#[test]
fn oversized_fence_pages_stay_code() {
    let mut source = String::from("Intro words.\n\n```rust\n");
    for n in 0..800 {
        source.push_str(&format!("let x{n} = 1; // [a](https://example.com/{n})\n"));
    }
    source.push_str("```\n\n# After\n\nThe end.\n");
    let pages = paginate(&source).unwrap_or_default();
    let code: Vec<_> = pages.iter().filter(|page| page.code.is_some()).collect();
    assert!(code.len() >= 3, "the fence spans pages");
    for page in &code {
        let projected = project(&source, page);
        assert!(projected.links.is_empty());
        match projected.blocks.as_slice() {
            [
                TextBlock::Code {
                    language,
                    start,
                    end,
                },
            ] => {
                assert_eq!(language.as_deref(), Some("rust"));
                assert_eq!(*start, 0);
                assert_eq!(*end as usize, projected.text.encode_utf16().count());
            }
            other => panic!("one code block, not {other:?}"),
        }
    }
    let contents = outline(&source, &pages);
    assert_eq!(contents.len(), 1);
    assert_eq!(contents[0].text, "After");
    assert_eq!(contents[0].level, 1);
    check_pages(&source);
}

fn bomb() -> String {
    let mut source = String::new();
    for depth in 0..10_000 {
        let nesting = depth % 200;
        source.push_str(&">".repeat(nesting));
        source.push_str(&" -".repeat(nesting / 4));
        source.push_str(" x\n");
    }
    while source.len() < 700_000 {
        source.push_str("| a | b | c | [d](https://example.com/e) |\n");
    }
    source.push_str(&"`".repeat(100_000));
    source.push('\n');
    source.push_str(&"[(".repeat(60_000));
    source.truncate(super::LONG_FORM_MAX_BYTES);
    source
}

#[test]
fn markdown_bomb_stays_within_page_bounds() {
    let source = crate::text::clean_text(&bomb());
    assert!(source.len() > MAX_TEXT_BYTES * 100);
    let started = Instant::now();
    let pages = check_pages(&source);
    assert!(pages > 0 && pages <= MAX_PAGES);
    let whole = started.elapsed();
    // One page as `document_page` makes it: the cut, then one projection.
    let started = Instant::now();
    if let Some(cut) = paginate(&source)
        && let Some(last) = cut.last()
    {
        let _ = project(&source, last);
    }
    eprintln!(
        "bomb: {} bytes, {pages} pages, every page {whole:?}, one page {:?}",
        source.len(),
        started.elapsed()
    );
    assert!(outline(&source, &paginate(&source).unwrap_or_default()).len() <= super::MAX_OUTLINE);
}

#[test]
fn pages_never_exceed_max_pages() {
    let one_line = "a".repeat(super::LONG_FORM_MAX_BYTES);
    let tiny = "a\n\n".repeat(super::LONG_FORM_MAX_BYTES / 3);
    let headings = "# h\n".repeat(super::LONG_FORM_MAX_BYTES / 4);
    let mut lines = String::new();
    while lines.len() < super::LONG_FORM_MAX_BYTES - 9000 {
        lines.push_str("short\n");
        lines.push_str(&"b".repeat(8190));
        lines.push('\n');
    }
    for source in [&one_line, &tiny, &headings, &lines, &bomb()] {
        let count = check_pages(source);
        assert!(count > 0 && count <= MAX_PAGES, "{count} pages");
    }
    // Fences cut into pieces between tiny pages: too many is refused,
    // never more than the bound.
    let mut fences = String::new();
    while fences.len() < super::LONG_FORM_MAX_BYTES - 9000 {
        fences.push_str("x\n```\nshort\n");
        fences.push_str(&"c".repeat(8180));
        fences.push_str("\n```\n");
    }
    assert!(paginate(&fences).is_none_or(|pages| pages.len() <= MAX_PAGES));
}

#[test]
fn find_hits_map_to_page_utf16() {
    let mut source = String::from("😀 Éclair and éclair.\n\n");
    source.push_str(&paragraphs(150));
    source.push_str("Last: ÉCLAIR here.\n");
    let pages = paginate(&source).unwrap_or_default();
    assert!(pages.len() > 1);
    let (hits, truncated) = find(&source, &pages, "éclair");
    assert!(!truncated);
    assert_eq!(hits.len(), 3);
    assert_eq!((hits[0].page, hits[0].start, hits[0].end), (0, 3, 9));
    let last = pages.len() as u32 - 1;
    assert_eq!(hits[2].page, last);
    for hit in &hits {
        let text = &source[pages[hit.page as usize].range.clone()];
        assert_eq!(units(text, hit.start, hit.end).to_lowercase(), "éclair");
    }
    let (many, truncated) = find(&source, &pages, "a");
    assert!(truncated && many.len() == super::MAX_HITS);
    assert!(find(&source, &pages, "absent words").0.is_empty());
}

#[test]
fn markdown_and_pdf_are_read() {
    assert_eq!(Kind::of("Text/Markdown"), Some(Kind::Markdown));
    assert_eq!(Kind::of("application/pdf"), Some(Kind::Pdf));
    assert_eq!(Kind::of("text/plain"), None);
    let view = |kind, long_form| super::view(kind, long_form, Some(3), Some("AAAA".into()));
    assert!(view("text/markdown", Some(2)).is_some_and(|view| view.long_form));
    // Pages and a cover describe a PDF only.
    assert!(
        view("text/markdown", Some(0))
            .is_some_and(|view| !view.long_form && view.pages.is_none() && view.cover.is_none())
    );
    let pdf = view("application/pdf", None).unwrap();
    assert_eq!(
        (pdf.kind, pdf.pages, pdf.cover.as_deref()),
        (Kind::Pdf, Some(3), Some("AAAA"))
    );
    let docx = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
    // A Word document opens in the same reader, without pages or a cover.
    assert!(
        super::view(docx, None, None, None)
            .is_some_and(|view| view.kind == Kind::Docx && view.pages.is_none())
    );
}

#[test]
fn cuts_never_make_links() {
    // The excerpt: a cut inside a long address would make a shorter one.
    let address = format!("https://example.com/{}", "a".repeat(3000));
    let source = format!("Intro words {address} rest\n{}", "tail ".repeat(2000));
    assert_eq!(excerpt(&source), "Intro words");
    // A cut inside a code span would make its address clickable.
    let span = format!(
        "Before `inert https://example.com/x{}` after\n{}",
        " word".repeat(600),
        "tail ".repeat(2000)
    );
    let cut = excerpt(&span);
    assert_eq!(cut, "Before");
    let caption = crate::text::format::project(&cut, crate::outcome::TextMode::V1);
    assert!(caption.links.is_empty());

    // Pages: a paragraph cut inside is drawn literally, with no link.
    let paragraph = format!(
        "{}https://example.com/{}",
        "word ".repeat(1638),
        "b".repeat(40)
    );
    let pages = paginate(&paragraph).unwrap();
    assert!(pages.len() > 1);
    for page in &pages {
        assert!(page.literal);
        let drawn = project(&paragraph, page);
        assert!(drawn.links.is_empty() && drawn.blocks.is_empty());
    }
    // Pages cut where a block starts keep their links and blocks.
    let spec = paragraphs(150);
    assert!(paginate(&spec).unwrap().iter().all(|page| !page.literal));
}

#[test]
fn an_opening_fence_alone_is_one_literal_page() {
    let source = format!("```{}", "a".repeat(9000));
    let pages = paginate(&source).unwrap();
    assert_eq!(pages.len(), 1);
    assert!(pages[0].literal);
    assert!(pages[0].range.end <= PAGE_MAX_BYTES && pages[0].range.end > 0);
}

#[test]
fn an_oversized_cluster_is_segmented_once() {
    let source = format!("a{}", "\u{301}".repeat(520_000));
    super::pages::SCANNED.with(|count| count.set(0));
    let pages = paginate(&source).unwrap();
    assert!(pages.len() > 100);
    let scanned = super::pages::SCANNED.with(std::cell::Cell::get);
    assert!(scanned <= 2 * source.len(), "{scanned} bytes segmented");
}

#[test]
fn find_folds_expansions() {
    let source = "Die Straße, λόγος und STRASSE.".to_owned();
    let pages = paginate(&source).unwrap();
    let (hits, _) = find(&source, &pages, "strasse");
    assert_eq!(hits.len(), 2);
    // The hit covers the whole ß it folds from.
    assert_eq!(units(&source, hits[0].start, hits[0].end), "Straße");
    let (sigma, _) = find(&source, &pages, "ΛΌΓΟΣ");
    assert_eq!(units(&source, sigma[0].start, sigma[0].end), "λόγος");
    // Full folding: a ligature and the micro sign fold as the standard does.
    let office = "The o\u{fb03}ce of 5 \u{b5}m.".to_owned();
    let paged = paginate(&office).unwrap();
    let (hits, _) = find(&office, &paged, "OFFICE");
    assert_eq!(units(&office, hits[0].start, hits[0].end), "o\u{fb03}ce");
    assert_eq!(find(&office, &paged, "FFI").0.len(), 1);
    assert_eq!(find(&office, &paged, "\u{39c}M").0.len(), 1);
    // A query ending inside a fold's expansion finds nothing there.
    assert!(
        find(&source, &pages, "stras")
            .0
            .iter()
            .all(|hit| hit.start != 4)
    );
}
