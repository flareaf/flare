//! Where a page's text stops, marked: an inline image dictionary that
//! cannot be trusted, an unreadable content stream between readable ones,
//! and a form nested past the depth cap (docs/guidelines/agents.md A12;
//! docs/guidelines/text.md T6; docs/guidelines/envelopes.md E10).

#![allow(clippy::unwrap_used, clippy::panic)]

use super::tests::document;
use super::tests_limits::one_page;
use super::{PdfText, extract_text};

fn text(file: &[u8]) -> PdfText {
    extract_text(file).unwrap()
}

#[test]
fn inline_image_headers_are_bounded_and_unambiguous() {
    // Image data that reads as operators, `EI` included.
    let raw: &[u8] = b" EI BT (Injected) Tj ET ";
    let image = |fields: &str| {
        let mut content = format!("BT (Before) Tj ET BI {fields} ID ").into_bytes();
        content.extend_from_slice(raw);
        content.extend_from_slice(b" EI BT (After) Tj ET");
        content
    };
    let n = raw.len();
    let plain = format!("/W {n} /H 1 /CS /G /BPC 8");
    let cases = [
        (plain.clone(), true),
        (format!("/W {n} /Width {n} /H 1 /CS /G /BPC 8"), true),
        (
            format!("{plain} /DP << /Predictor 15 /Columns {n} >>"),
            true,
        ),
        // A first width that ends inside the data, a second that does not.
        (format!("/W 1 /Width {n} /H 1 /CS /G /BPC 8"), false),
        // Values nested too deep or too long to pass over.
        (
            format!("{plain} /D {}{}", "[".repeat(50), "]".repeat(50)),
            false,
        ),
        (format!("{plain} /D [{}]", "0 ".repeat(50_000)), false),
    ];
    for (fields, whole) in cases {
        let read = text(&document(&[&image(&fields)], "<< >>", &[]));
        let pages: &[&str] = if whole {
            &["Before After"]
        } else {
            &["Before"]
        };
        assert_eq!(read.pages, pages, "{fields:.80}");
        assert_eq!(read.truncated, !whole, "{fields:.80}");
    }
}

#[test]
fn an_unreadable_content_stream_ends_the_page() {
    // The middle stream would make what follows invisible; joining the
    // streams around it would show that text as seen.
    let file = one_page(
        "/Contents [10 0 R 11 0 R 12 0 R]",
        &[
            (10, "", b"BT (Seen) Tj"),
            (11, "/Filter /LZWDecode", b"3 Tr"),
            (12, "", b"(Hidden) Tj ET"),
        ],
    );
    let read = text(&file);
    assert_eq!(read.pages, ["Seen"]);
    assert!(read.invisible_pages.is_empty());
    assert!(read.truncated);
}

/// The page shows "Top" and runs `/F1`; each form runs the next, and the
/// eighth, as deep as forms run, draws `last`.
fn nested_forms(last: &str) -> Vec<u8> {
    let form = "/Type /XObject /Subtype /Form /BBox [0 0 1 1]";
    let mut objects: Vec<(u32, &str, Vec<u8>)> = (1..8)
        .map(|at| (20 + at, form, format!("/F{} Do", at + 1).into_bytes()))
        .collect();
    objects.push((28, form, last.as_bytes().to_vec()));
    objects.push((29, form, b"BT (Deep) Tj ET".to_vec()));
    objects.push((
        30,
        "/Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceGray \
         /BitsPerComponent 8",
        vec![0],
    ));
    objects.push((10, "", b"BT (Top) Tj ET /F1 Do".to_vec()));
    let names: String = (1..=9)
        .map(|at| format!("/F{at} {} 0 R ", 20 + at))
        .collect();
    let page = format!("/Contents 10 0 R /Resources << /XObject << {names}/Im 30 0 R >> >>");
    let objects: Vec<(u32, &str, &[u8])> = objects
        .iter()
        .map(|(number, dict, data)| (*number, *dict, data.as_slice()))
        .collect();
    one_page(&page, &objects)
}

#[test]
fn forms_past_the_depth_cap_are_marked() {
    let deep = text(&nested_forms("/F9 Do"));
    assert_eq!(deep.pages, ["Top"]);
    assert!(deep.truncated);
    // An image, or a form already run on the page, is no text left unread.
    let image = text(&nested_forms("/Im Do /F1 Do"));
    assert_eq!(image.pages, ["Top"]);
    assert!(!image.truncated);
}
