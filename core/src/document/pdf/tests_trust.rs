//! What the reader must never let through as clear: encryption it saw
//! only in recovery, in a repeated key, past a cap or in a dictionary it
//! could not decode; keys PDF.js would read differently; and a link named
//! by anything but its checked reference (docs/guidelines/envelopes.md
//! E10; docs/guidelines/text.md T4, T6).

#![allow(clippy::unwrap_used, clippy::panic)]

use super::{Limits, PdfError, PdfFacts, PdfLink, inspect, inspect_with, page_links};
use crate::support::pdf::{Pdf, annotated, encrypted, uri};

const KEY: &str = "<< /Filter /Standard /V 2 /R 3 /Length 128 /P -4 /O <00> /U <00> >>";

/// Catalog, tree, one page and an encryption dictionary as object 4.
fn base() -> Pdf {
    let mut pdf = Pdf::new();
    pdf.object(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .object(2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>")
        .object(3, "<< /Type /Page /Parent 2 0 R >>")
        .object(4, KEY);
    pdf
}

/// `file` with its `startxref` pointing nowhere, so it must be recovered.
fn broken(file: &[u8]) -> Vec<u8> {
    let at = file
        .windows(9)
        .rposition(|part| part == b"startxref")
        .unwrap();
    let mut wrong = file[..at].to_vec();
    wrong.extend_from_slice(b"startxref\n17\n%%EOF\n");
    wrong
}

fn protected(file: &[u8]) -> bool {
    match inspect(file) {
        Ok(facts) => facts.protected,
        Err(error) => error == PdfError::Encrypted,
    }
}

#[test]
fn encryption_seen_in_recovery_stays_protected() {
    let mut pdf = base();
    // An early trailer names the key and no root; the later one is clean.
    pdf.raw(b"trailer\n<< /Size 5 /Encrypt 4 0 R /ID [<01> <01>] >>\n");
    let file = broken(&pdf.classic("/Root 1 0 R"));
    assert_eq!(
        inspect(file.as_slice()),
        Ok(PdfFacts {
            pages: 1,
            protected: true
        })
    );
    assert_eq!(page_links(file.as_slice(), 0), Ok(Vec::new()));
}

#[test]
fn every_encrypt_entry_counts_and_conflicts_fail_closed() {
    // PDF.js reads the last of a repeated key.
    let file = base().classic("/Root 1 0 R /Encrypt null /Encrypt 4 0 R");
    assert_eq!(inspect(file.as_slice()), Err(PdfError::Encrypted));
    let file = base().classic("/Root 1 0 R /Root 3 0 R");
    assert_eq!(inspect(file.as_slice()), Err(PdfError::Malformed));
    // The same value twice reads the same either way.
    let file = base().classic("/Root 1 0 R /Root 1 0 R");
    assert!(inspect(file.as_slice()).is_ok_and(|facts| !facts.protected));
    // A link or its action read one way here and another by PDF.js.
    for body in [
        "/Subtype /Link /A << /S /URI /URI (https://example.com/a) /S /Launch >>",
        "/Subtype /Text /Subtype /Link /A << /S /URI /URI (https://example.com/a) >>",
    ] {
        let file = annotated(&[body]);
        assert_eq!(page_links(file.as_slice(), 0), Err(PdfError::Malformed));
    }
}

#[test]
fn an_xref_stream_names_encryption_before_its_rows_decode() {
    // An incremental update whose cross-reference stream cannot be
    // decoded, its /XRef mark past the first 256 bytes of the object.
    let mut file = base().classic("/Root 1 0 R");
    let at = file.len();
    let pad = "x".repeat(300);
    file.extend_from_slice(
        format!(
            "9 0 obj\n<< /Pad ({pad}) /Type /XRef /Size 10 /W [1 4 2] /Root 1 0 R \
             /Encrypt 4 0 R /Filter /LZWDecode /Length 4 >>\nstream\nabcd\nendstream\n\
             endobj\nstartxref\n{at}\n%%EOF\n"
        )
        .as_bytes(),
    );
    assert!(protected(&file));
    assert_eq!(page_links(file.as_slice(), 0), Ok(Vec::new()));
}

#[test]
fn recovery_that_cannot_rule_encryption_out_is_never_clear() {
    for tail in [
        "7 0 obj\n<< /Type /XRef /Encrypt 4 0 R /W [1 2 1] ) >>\nendobj\n",
        "trailer\n<< /Root 1 0 R /Encrypt ) >>\n",
    ] {
        let mut pdf = base();
        pdf.raw(tail.as_bytes());
        let file = broken(&pdf.classic("/Root 1 0 R"));
        assert!(inspect(file.as_slice()).is_err(), "{tail}");
    }
}

#[test]
fn encryption_survives_a_cap_or_the_clock() {
    // Enough to read the table and its trailer, not to walk 300 pages.
    let starved = Limits {
        fuel: 12_000,
        ..Limits::default()
    };
    assert_eq!(
        inspect_with(encrypted(300).as_slice(), starved),
        Err(PdfError::Encrypted)
    );
    assert_eq!(
        inspect(encrypted(2001).as_slice()),
        Err(PdfError::Encrypted)
    );
}

/// Annotation 12 written as `12 {head} obj` and listed under generation
/// `{listed}`, each one digit; the page names it `12 3 R`.
fn generations(head: u8, listed: u8) -> Vec<u8> {
    let mut pdf = Pdf::new();
    pdf.object(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .object(2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>")
        .object(
            3,
            "<< /Type /Page /Parent 2 0 R /Annots [<< /Subtype /Link \
             /A << /S /URI /URI (https://example.com/d) >> >> 12 3 R] >>",
        )
        .object(12, &format!("<< {} >>", uri("https://example.com/i")));
    let mut file = pdf.classic("/Root 1 0 R");
    let at = find(&file, b"\n12 0 obj") + 1;
    file[at + 3] = b'0' + head;
    let entry = find(&file, format!("{at:010} 00000 n").as_bytes());
    file[entry + 15] = b'0' + listed;
    file
}

fn find(file: &[u8], part: &[u8]) -> usize {
    file.windows(part.len())
        .position(|window| window == part)
        .unwrap()
}

#[test]
fn links_name_their_own_checked_annotation() {
    let address = "https://example.com/plan";
    // A Launch action with the same address first: it is never listed.
    let file = annotated(&[
        &format!("/Subtype /Link /A << /S /Launch /F ({address}) >>"),
        &uri(address),
    ]);
    assert_eq!(
        page_links(file.as_slice(), 0),
        Ok(vec![PdfLink {
            annotation: 1,
            reference: (11, 0),
            uri: address.to_owned(),
        }])
    );
    // A direct annotation is never listed; a checked generation is named.
    let links = page_links(generations(3, 3).as_slice(), 0).unwrap();
    let ids: Vec<_> = links.iter().map(PdfLink::renderer_id).collect();
    assert_eq!(ids, ["12R3"]);
    assert_eq!(links[0].annotation, 1);
    // A generation the head or the cross-reference denies names nothing.
    for (head, listed) in [(0, 3), (3, 0)] {
        assert_eq!(
            page_links(generations(head, listed).as_slice(), 0),
            Ok(Vec::new())
        );
    }
}
