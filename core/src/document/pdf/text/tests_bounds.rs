//! PDF text extraction against hostile and edge-case files: a wide page
//! tree, item, code-space and depth bombs, inline image data that reads as
//! operators, long strings, malformed tokens, a cut at the page cap and a
//! mixed-width map (docs/guidelines/agents.md A12;
//! docs/guidelines/text.md T2, T6; docs/guidelines/envelopes.md E10).

#![allow(clippy::unwrap_used, clippy::panic)]

use std::time::Instant;

use super::tests::document;
use super::{MAX_PAGE_TEXT, PdfText, TEXT_CLOCK, extract_text};
use crate::document::pdf::{MAX_PDF_PAGES, PdfError};
use crate::support::pdf::{Pdf, deflate};

fn text(file: &[u8]) -> PdfText {
    extract_text(file).unwrap()
}

/// One page showing `content`, where `/F1` maps its codes through `cmap`.
fn mapped(content: &[u8], cmap: &[u8]) -> Vec<u8> {
    let mut pdf = Pdf::new();
    pdf.object(1, "<< /Type /Catalog /Pages 2 0 R >>");
    pdf.object(
        2,
        "<< /Type /Pages /Kids [3 0 R] /Count 1 /Resources << /Font << /F1 5 0 R >> >> >>",
    );
    pdf.object(3, "<< /Type /Page /Parent 2 0 R /Contents 4 0 R >>");
    pdf.stream(4, "/Filter /FlateDecode", &deflate(content));
    pdf.object(5, "<< /Type /Font /Subtype /Type1 /ToUnicode 6 0 R >>");
    pdf.stream(6, "/Filter /FlateDecode", &deflate(cmap));
    pdf.classic("/Root 1 0 R")
}

#[test]
fn wide_page_tree_shares_its_resources() {
    // A thousand inline fonts on the root, inherited by 60,000 kids: one
    // copy per kid would be sixty million dictionary entries.
    let entries: String = (0..1000).map(|at| format!("/F{at} {at} ")).collect();
    let kids: String = (0..60_000u32)
        .map(|at| format!("{} 0 R ", 10 + at))
        .collect();
    let mut pdf = Pdf::new();
    pdf.object(1, "<< /Type /Catalog /Pages 2 0 R >>");
    pdf.object(
        2,
        &format!("<< /Type /Pages /Kids [{kids}] /Resources << /Font << {entries} >> >> >>"),
    );
    for at in 0..=MAX_PDF_PAGES {
        pdf.object(10 + at, "<< /Type /Page /Parent 2 0 R >>");
    }
    let file = pdf.classic("/Root 1 0 R");
    let started = Instant::now();
    assert_eq!(extract_text(file.as_slice()), Err(PdfError::TooLarge));
    assert!(started.elapsed() < TEXT_CLOCK);
}

#[test]
fn tj_numbers_count_toward_the_item_cap() {
    let mut content = b"BT (Before) Tj [".to_vec();
    content.extend(b"0 ".repeat(70_000));
    content.extend_from_slice(b"(After)] TJ ET");
    let read = text(&document(&[&content], "<< >>", &[]));
    assert_eq!(read.pages, vec!["Before".to_owned()]);
    assert!(read.truncated);
}

#[test]
fn code_space_bomb_is_capped() {
    // 100,000 three-byte code-space ranges that never match, then a map
    // for "a": each of 20,000 codes would scan them all at every width.
    let mut cmap = b"begincmap\n".to_vec();
    for _ in 0..1000 {
        cmap.extend_from_slice(b"100 begincodespacerange\n");
        cmap.extend(b"<000000> <000001>\n".repeat(100));
        cmap.extend_from_slice(b"endcodespacerange\n");
    }
    cmap.extend_from_slice(b"1 beginbfchar <61> <0062> endbfchar endcmap");
    let content = format!("BT /F1 1 Tf ({}) Tj ET", "a".repeat(20_000));
    let read = text(&mapped(content.as_bytes(), &cmap));
    assert_eq!(read.pages, vec!["b".repeat(20_000)]);
}

#[test]
fn graphics_state_depth_never_restores_the_wrong_state() {
    // Past the depth limit a `q` saves nothing, so its `Q` would restore
    // the visible state below it and show the hidden words as seen.
    let mut deep = b"BT (Seen) Tj ET ".to_vec();
    deep.extend(b"q ".repeat(64));
    deep.extend_from_slice(b"BT 3 Tr q Q (Hidden) Tj ET");
    deep.extend(b" Q".repeat(64));
    // A `Q` with nothing saved restores nothing.
    let unmatched: &[u8] = b"BT 3 Tr Q (Scanned) Tj ET";
    let read = text(&document(&[&deep, unmatched], "<< >>", &[]));
    assert_eq!(read.pages, vec!["Seen".to_owned(), "Scanned".to_owned()]);
    assert_eq!(read.invisible_pages, vec![2]);
    assert!(read.truncated);
}

#[test]
fn inline_images_end_where_their_data_does() {
    // Image data that reads as operators, `EI` included.
    let raw: &[u8] = b" EI BT (Injected) Tj ET ";
    let mut unfiltered = format!("BI /W {} /H 1 /CS /G /BPC 8 ID ", raw.len()).into_bytes();
    unfiltered.extend_from_slice(raw);
    unfiltered.extend_from_slice(b" EI BT (Caption) Tj ET");
    let mut flate = b"BI /W 24 /H 1 /CS /G /BPC 8 /F /Fl ID ".to_vec();
    flate.extend(deflate(raw));
    flate.extend_from_slice(b"\nEI BT (Flated) Tj ET");
    let jpeg: &[u8] = b"BI /W 1 /H 1 /CS /G /BPC 8 /F /DCT ID \xff\xd8\xff\xe0\x00\x06 EI \
        \xff\xda\x00\x02 EI (Injected) Tj \xff\xd9 EI BT (Jpeg) Tj ET";
    let hex: &[u8] = b"BI /W 2 /H 1 /CS /G /BPC 8 /F /AHx ID 4549> EI BT (Hex) Tj ET";
    // An LZW image's end is not known: the page stops at it.
    let unknown: &[u8] = b"BT (Before) Tj ET BI /W 1 /H 1 /CS /G /BPC 8 /F /LZW ID \x80 EI \
        BT (Injected) Tj ET EI BT (After) Tj ET";
    let read = text(&document(
        &[&unfiltered, &flate, jpeg, hex, unknown],
        "<< >>",
        &[],
    ));
    assert_eq!(read.pages, ["Caption", "Flated", "Jpeg", "Hex", "Before"]);
    assert!(read.truncated);
}

#[test]
fn long_text_operands_are_read_whole() {
    let long = "x".repeat(10 * 1024);
    let content = format!("BT ({long}) Tj [({long})] TJ ET");
    let read = text(&document(&[content.as_bytes()], "<< >>", &[]));
    assert_eq!(read.pages, vec![format!("{long}{long}")]);
    assert!(!read.truncated);
}

#[test]
fn malformed_tokens_are_reported() {
    let damaged: &[u8] = b"BT (Kept) Tj ET ) BT (Lost) Tj ET";
    let read = text(&document(&[damaged], "<< >>", &[]));
    assert_eq!(read.pages, vec!["Kept".to_owned()]);
    assert!(read.truncated);
    // Damage before any text is a malformed file, not a scan.
    let nothing: &[u8] = b") BT (Lost) Tj ET";
    assert_eq!(
        extract_text(document(&[nothing], "<< >>", &[]).as_slice()),
        Err(PdfError::Malformed)
    );
}

#[test]
fn the_page_cap_keeps_graphemes_whole() {
    // "e" and a combining acute accent cross the cap: both go.
    let cmap = b"begincmap 1 begincodespacerange <00> <ff> endcodespacerange \
        1 beginbfchar <01> <00650301> endbfchar endcmap";
    let content = format!(
        "BT ({}) Tj /F1 1 Tf <01> Tj ET",
        "a".repeat(MAX_PAGE_TEXT - 1)
    );
    let read = text(&mapped(content.as_bytes(), cmap));
    assert_eq!(read.pages, vec!["a".repeat(MAX_PAGE_TEXT - 1)]);
    assert!(read.truncated);
}

#[test]
fn mixed_width_ranges_resolve_by_width() {
    // One two-byte range below nine one-byte ranges: a search across
    // widths finds only the narrow ones near the wide code.
    let narrow: String = (0..9u8)
        .map(|at| {
            format!(
                "<{:02x}> <{:02x}> <00{:02x}> ",
                0x20 + at,
                0x20 + at,
                0x41 + at
            )
        })
        .collect();
    let cmap = format!(
        "begincmap 2 begincodespacerange <20> <7e> <0000> <00ff> endcodespacerange \
         1 beginbfrange <0000> <00ff> <4e00> endbfrange \
         9 beginbfrange {narrow}endbfrange endcmap"
    );
    let read = text(&mapped(b"BT /F1 1 Tf <00f021> Tj ET", cmap.as_bytes()));
    assert_eq!(read.pages, vec!["\u{4ef0}B".to_owned()]);
}
