//! PDF text extraction at its shared limits: an inline image's declared
//! length, inline Flate against the call's decoded bytes, a `TJ` array past
//! its text allowance, the fonts kept, and content or form streams that
//! cannot be read (docs/guidelines/agents.md A12;
//! docs/guidelines/text.md T6; docs/guidelines/envelopes.md E10).

#![allow(clippy::unwrap_used, clippy::panic)]

use super::font_cache::{Fonts, KEEP_FONTS};
use super::operand::{MAX_OPERAND_TEXT, operand};
use super::tests::document;
use super::{PdfText, extract_text, extract_text_with, text_limits};
use crate::document::pdf::lexer::{Budget, Dict, Obj, Token};
use crate::document::pdf::reader::Doc;
use crate::document::pdf::{Borrowed, Limits, PdfError};
use crate::support::pdf::{Pdf, deflate};

fn text(file: &[u8]) -> PdfText {
    extract_text(file).unwrap()
}

#[test]
fn inline_image_length_only_checks_the_end() {
    // A declared length that ends inside the data, before an `EI` there.
    let raw: &[u8] = b" EI BT (Injected) Tj ET ";
    let image = |length: usize| {
        let mut content = format!(
            "BT (Before) Tj ET BI /W {} /H 1 /CS /G /BPC 8 /L {length} ID ",
            raw.len()
        )
        .into_bytes();
        content.extend_from_slice(raw);
        content.extend_from_slice(b" EI BT (After) Tj ET");
        content
    };
    let agrees = text(&document(&[&image(raw.len())], "<< >>", &[]));
    assert_eq!(agrees.pages, ["Before After"]);
    assert!(!agrees.truncated);
    let wrong = text(&document(&[&image(1)], "<< >>", &[]));
    assert_eq!(wrong.pages, ["Before"]);
    assert!(wrong.truncated);
}

#[test]
fn inline_flate_counts_against_the_decoded_bytes() {
    let zeros = deflate(&[0; 40_000]);
    let image = |before: &[u8], after: &[u8]| {
        let mut content = before.to_vec();
        content.extend_from_slice(b" BI /W 1 /H 1 /CS /G /BPC 8 /F /Fl ID ");
        content.extend_from_slice(&zeros);
        content.extend_from_slice(b"\nEI ");
        content.extend_from_slice(after);
        content
    };
    let first = image(b"BT (First) Tj ET", b"BT (Second) Tj ET");
    let second = image(b"", b"BT (After) Tj ET");
    // Each image fits the call's decoded bytes alone; both do not.
    let shared = Limits {
        decoded: 64 * 1024,
        ..text_limits()
    };
    let file = document(&[&first, &second], "<< >>", &[]);
    let read = extract_text_with(file.as_slice(), shared).unwrap();
    assert_eq!(read.pages, ["First Second", ""]);
    assert!(read.truncated);
    // One stream's cap holds for inline data too.
    let one = Limits {
        inflated: 32 * 1024,
        ..text_limits()
    };
    let file = document(&[&second], "<< >>", &[]);
    assert_eq!(
        extract_text_with(file.as_slice(), one),
        Err(PdfError::TooLarge)
    );
}

#[test]
fn tj_strings_past_the_allowance_hold_nothing() {
    let mut array = format!("[({})", "a".repeat(MAX_OPERAND_TEXT - 1)).into_bytes();
    for _ in 0..50 {
        array.extend_from_slice(b" (");
        array.extend(b"b".repeat(64 * 1024));
        array.push(b')');
    }
    array.push(b']');
    let budget = Budget::new(text_limits());
    let (mut at, mut clipped) = (1, false);
    let read = operand(&budget, &array, &mut at, Token::ArrayOpen, &mut clipped).unwrap();
    let Some(Obj::Array(items)) = read else {
        panic!("not an array: {read:?}");
    };
    assert!(clipped);
    assert_eq!(items.len(), 51);
    assert_eq!(items[1], Obj::Str(b"b".to_vec()));
    assert!(items[2..].iter().all(|item| *item == Obj::Null));
    let held: usize = items
        .iter()
        .map(|item| match item {
            Obj::Str(bytes) => bytes.capacity(),
            _ => 0,
        })
        .sum();
    assert!(held <= 2 * MAX_OPERAND_TEXT, "{held} bytes held");
}

#[test]
fn fonts_kept_stay_under_one_limit() {
    let file = document(&[b"BT ET"], "<< >>", &[]);
    let src = Borrowed(file.as_slice());
    let mut doc = Doc::new(&src, text_limits()).unwrap();
    doc.index().unwrap();
    // More direct fonts than may be kept, each named in a content stream.
    let simple = Obj::Dict(Dict(vec![(
        b"Subtype".to_vec(),
        Obj::Name(b"Type1".to_vec()),
    )]));
    let dict = Dict(
        (0..KEEP_FONTS + 50)
            .map(|at| (format!("F{at}").into_bytes(), simple.clone()))
            .collect(),
    );
    let mut fonts = Fonts::default();
    fonts.enter();
    for at in 0..KEEP_FONTS + 50 {
        fonts
            .get(&mut doc, &dict, format!("F{at}").as_bytes())
            .unwrap();
    }
    assert_eq!(fonts.kept(), KEEP_FONTS);
    // A form inside keeps nothing more, and leaving lets its names go.
    fonts.enter();
    fonts.get(&mut doc, &dict, b"F0").unwrap();
    assert_eq!(fonts.kept(), KEEP_FONTS);
    fonts.leave();
    fonts.leave();
    assert_eq!(fonts.kept(), 0);
}

/// One page with `page` as its dictionary's extra entries and resources,
/// and `objects` from 10 on: streams with their dictionaries.
pub(super) fn one_page(page: &str, objects: &[(u32, &str, &[u8])]) -> Vec<u8> {
    let mut pdf = Pdf::new();
    pdf.object(1, "<< /Type /Catalog /Pages 2 0 R >>");
    pdf.object(2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>");
    pdf.object(3, &format!("<< /Type /Page /Parent 2 0 R {page} >>"));
    for (number, dict, data) in objects {
        pdf.stream(*number, dict, data);
    }
    pdf.classic("/Root 1 0 R")
}

#[test]
fn unreadable_content_and_forms_are_incomplete() {
    let broken: &[u8] = b"not zlib";
    // A page whose second content stream cannot be decoded.
    let part = one_page(
        "/Contents [10 0 R 11 0 R]",
        &[
            (10, "", b"BT (Seen) Tj ET"),
            (11, "/Filter /FlateDecode", broken),
        ],
    );
    let read = text(&part);
    assert_eq!(read.pages, ["Seen"]);
    assert!(read.truncated);
    // A form whose stream cannot be decoded.
    let form = one_page(
        "/Contents 10 0 R /Resources << /XObject << /Fx 11 0 R >> >>",
        &[
            (10, "", b"/Fx Do BT (Drawn) Tj ET"),
            (11, "/Subtype /Form /Filter /FlateDecode", broken),
        ],
    );
    let read = text(&form);
    assert_eq!(read.pages, ["Drawn"]);
    assert!(read.truncated);
    // Nothing readable at all is a malformed file, not a scan.
    let missing = one_page("/Contents 99 0 R", &[]);
    assert_eq!(extract_text(missing.as_slice()), Err(PdfError::Malformed));
}
