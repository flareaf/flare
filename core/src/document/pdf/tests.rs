//! The bounded PDF reader against well-formed, broken and hostile files
//! (docs/guidelines/envelopes.md E10; docs/guidelines/text.md T4, T6).

#![allow(clippy::unwrap_used, clippy::panic)]

use std::time::Duration;

use super::pages::page_links_with;
use super::{Limits, PdfError, PdfFacts, inspect, inspect_with, page_count, page_links};
use crate::support::pdf::{Pdf, annotated, bomb, compressed, encrypted, pages, sealed_tree, uri};

fn facts(pages: u32) -> Result<PdfFacts, PdfError> {
    Ok(PdfFacts {
        pages,
        protected: false,
    })
}

#[test]
fn classic_xref_counts_pages() {
    for count in [1, 3, 30] {
        assert_eq!(inspect(pages(count).as_slice()), facts(count));
    }
    assert_eq!(page_count(pages(7).as_slice()), Ok(7));
}

#[test]
fn xref_stream_and_object_streams() {
    assert_eq!(inspect(compressed(5).as_slice()), facts(5));
    assert_eq!(inspect(compressed(40).as_slice()), facts(40));
}

#[test]
fn prev_cycle_is_malformed() {
    let mut pdf = Pdf::new();
    pdf.object(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .object(2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>")
        .object(3, "<< /Type /Page /Parent 2 0 R >>");
    let file = pdf.classic_with(|start| format!("/Root 1 0 R /Prev {start}"));
    assert_eq!(inspect(file.as_slice()), Err(PdfError::Malformed));
}

#[test]
fn broken_xref_recovers() {
    // startxref names no table at all.
    let file = pages(4);
    let at = file
        .windows(9)
        .rposition(|part| part == b"startxref")
        .unwrap();
    let mut wrong = file[..at].to_vec();
    wrong.extend_from_slice(b"startxref\n17\n%%EOF\n");
    assert_eq!(inspect(wrong.as_slice()), facts(4));
    // The table is there, but every offset in it is off by one.
    let table = file.windows(5).position(|part| part == b"xref\n").unwrap();
    let mut shifted = file[..table].to_vec();
    for line in file[table..].split_inclusive(|byte| *byte == b'\n') {
        match line.strip_suffix(b" 00000 n \n") {
            Some(offset) => {
                let offset: u64 = std::str::from_utf8(offset).unwrap().parse().unwrap();
                shifted.extend_from_slice(format!("{:010} 00000 n \n", offset + 1).as_bytes());
            }
            None => shifted.extend_from_slice(line),
        }
    }
    assert_eq!(inspect(shifted.as_slice()), facts(4));
    // No cross-reference and no startxref: only objects and a trailer.
    let mut bare = file[..table].to_vec();
    bare.extend_from_slice(b"trailer\n<< /Root 1 0 R >>\n%%EOF\n");
    assert_eq!(inspect(bare.as_slice()), facts(4));
}

#[test]
fn lying_count_uses_leaves() {
    let mut pdf = Pdf::new();
    pdf.object(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .object(2, "<< /Type /Pages /Kids [5 0 R 3 0 R] /Count 99 >>")
        .object(
            5,
            "<< /Type /Pages /Parent 2 0 R /Kids [3 0 R 4 0 R] /Count 1 >>",
        )
        .object(3, "<< /Type /Page /Parent 5 0 R >>")
        .object(4, "<< /Type /Page /Parent 5 0 R >>");
    // Page 3 is reached twice: a tree that repeats a node is no tree.
    let repeated = pdf.classic("/Root 1 0 R");
    assert_eq!(inspect(repeated.as_slice()), Err(PdfError::Malformed));

    let mut pdf = Pdf::new();
    pdf.object(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .object(2, "<< /Type /Pages /Kids [5 0 R 6 0 R] /Count 99 >>")
        .object(
            5,
            "<< /Type /Pages /Parent 2 0 R /Kids [3 0 R 4 0 R] /Count 1 >>",
        )
        .object(3, "<< /Type /Page /Parent 5 0 R >>")
        .object(4, "<< /Type /Page /Parent 5 0 R >>")
        .object(6, "<< /Type /Page /Parent 2 0 R >>");
    assert_eq!(inspect(pdf.classic("/Root 1 0 R").as_slice()), facts(3));
}

#[test]
fn kids_cycle_is_malformed() {
    let mut pdf = Pdf::new();
    pdf.object(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .object(2, "<< /Type /Pages /Kids [5 0 R] /Count 1 >>")
        .object(5, "<< /Type /Pages /Parent 2 0 R /Kids [2 0 R] /Count 1 >>");
    assert_eq!(
        inspect(pdf.classic("/Root 1 0 R").as_slice()),
        Err(PdfError::Malformed)
    );
}

#[test]
fn deep_nesting_refused() {
    let deep = format!("{}1{}", "[".repeat(100), "]".repeat(100));
    let mut pdf = Pdf::new();
    pdf.object(
        1,
        &format!("<< /Type /Catalog /Pages 2 0 R /Deep {deep} >>"),
    )
    .object(2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>")
    .object(3, "<< /Type /Page /Parent 2 0 R >>");
    assert_eq!(
        inspect(pdf.classic("/Root 1 0 R").as_slice()),
        Err(PdfError::Malformed)
    );
    // A page tree deeper than the cap, each level one node.
    let mut pdf = Pdf::new();
    pdf.object(1, "<< /Type /Catalog /Pages 10 0 R >>");
    for level in 0..70 {
        pdf.object(
            10 + level,
            &format!("<< /Type /Pages /Kids [{} 0 R] >>", 11 + level),
        );
    }
    pdf.object(80, "<< /Type /Page >>");
    assert_eq!(
        inspect(pdf.classic("/Root 1 0 R").as_slice()),
        Err(PdfError::Malformed)
    );
}

#[test]
fn inflate_bomb_refused() {
    let small = Limits {
        inflated: 1024 * 1024,
        ..Limits::default()
    };
    let stream = "/Type /ObjStm /N 1 /First 4 /Filter /FlateDecode";
    // A bomb nothing reads costs nothing.
    let mut pdf = Pdf::new();
    pdf.object(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .stream(5, stream, &bomb(2 * 1024 * 1024))
        .object(2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>")
        .object(3, "<< /Type /Page /Parent 2 0 R >>");
    assert_eq!(
        inspect_with(pdf.classic("/Root 1 0 R").as_slice(), small),
        facts(1)
    );
    // The page tree inside it is too large to reach.
    let mut pdf = Pdf::new();
    pdf.object(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .stream(5, stream, &bomb(2 * 1024 * 1024))
        .member(2, 5, 0);
    let file = pdf.xref_stream(6, "/Root 1 0 R");
    assert_eq!(
        inspect_with(file.as_slice(), small),
        Err(PdfError::TooLarge)
    );
}

#[test]
fn object_flood_refused() {
    let mut file = b"%PDF-1.7\n1 0 obj\n<< >>\nendobj\n".to_vec();
    let at = file.len();
    file.extend_from_slice(
        format!("xref\n0 500001\ntrailer\n<< /Root 1 0 R >>\nstartxref\n{at}\n%%EOF\n").as_bytes(),
    );
    assert_eq!(inspect(file.as_slice()), Err(PdfError::TooLarge));
    // A cross-reference stream whose index claims as many.
    let mut pdf = Pdf::new();
    pdf.object(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .object(2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>")
        .object(3, "<< /Type /Page /Parent 2 0 R >>");
    let claimed = pdf.xref_stream(6, "/Root 1 0 R /Index [0 7 7 500000]");
    assert_eq!(inspect(claimed.as_slice()), Err(PdfError::TooLarge));
}

#[test]
fn fuel_exhaustion_times_out() {
    let starved = Limits {
        fuel: 2_000,
        ..Limits::default()
    };
    let file = pages(300);
    assert_eq!(
        inspect_with(file.as_slice(), starved),
        Err(PdfError::Timeout)
    );
    let late = Limits {
        clock: Duration::ZERO,
        ..Limits::default()
    };
    assert_eq!(inspect_with(file.as_slice(), late), Err(PdfError::Timeout));
    assert_eq!(
        page_links_with(file.as_slice(), 0, starved),
        Err(PdfError::Timeout)
    );
}

#[test]
fn encrypt_trailer_is_protected() {
    assert_eq!(
        inspect(encrypted(3).as_slice()),
        Ok(PdfFacts {
            pages: 3,
            protected: true
        })
    );
    // Its tree behind a key: protected, never malformed, never decrypted.
    assert_eq!(inspect(sealed_tree().as_slice()), Err(PdfError::Encrypted));
    assert_eq!(page_links(encrypted(1).as_slice(), 0), Ok(Vec::new()));
}

#[test]
fn non_pdf_malformed() {
    for file in [
        &b""[..],
        b"hello, world",
        b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR",
        b"%PDF-1.7\n",
        b"%PDF-1.7\ntrailer\n<< /Root 1 0 R >>\n",
    ] {
        assert_eq!(inspect(file), Err(PdfError::Malformed), "{file:?}");
    }
    let too_many = pages(2001);
    assert_eq!(inspect(too_many.as_slice()), Err(PdfError::TooLarge));
    assert_eq!(inspect(pages(2000).as_slice()), facts(2000));
}

#[test]
fn page_links_keep_uri_only() {
    let long = format!("https://example.com/{}", "a".repeat(2100));
    let file = annotated(&[
        &uri("https://example.com/a"),
        "/Subtype /Link /A << /S /Launch /F (calc.exe) >>",
        "/Subtype /Link /A << /S /GoToR /F (other.pdf) /D [0 /Fit] >>",
        "/Subtype /Link /A << /S /JavaScript /JS (app.alert\\(1\\)) >>",
        "/Subtype /Link /Dest [4 0 R /Fit]",
        "/Subtype /Text /A << /S /URI /URI (https://example.com/text) >>",
        &uri("javascript:alert(1)"),
        &uri(&long),
        &uri("mailto:someone@example.com"),
        &uri("http://example.org/b?c=d"),
    ]);
    let addresses = |file: &[u8], page| {
        page_links(file, page).map(|links| links.into_iter().map(|link| link.uri).collect())
    };
    assert_eq!(
        addresses(&file, 0),
        Ok(vec![
            "https://example.com/a".to_owned(),
            "javascript:alert(1)".to_owned(),
            "mailto:someone@example.com".to_owned(),
            "http://example.org/b?c=d".to_owned(),
        ])
    );
    assert_eq!(addresses(&file, 1), Ok(Vec::new()));
    let many: Vec<String> = (0..250)
        .map(|n| uri(&format!("https://example.com/{n}")))
        .collect();
    let refs: Vec<&str> = many.iter().map(String::as_str).collect();
    let links = addresses(&annotated(&refs), 0).unwrap();
    assert_eq!(links.len(), 200);
    assert_eq!(links[199], "https://example.com/199");
}
