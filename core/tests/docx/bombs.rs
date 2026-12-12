//! Hostile packages: every bomb ends in an error within the deadline, and
//! seeded byte flips never panic (docs/guidelines/text.md T7;
//! docs/guidelines/envelopes.md E1–E3; docs/guidelines/delivery.md
//! D11–D13).

use flare_core::document::docx::{self, DocxError};

use super::fixture::{self, Method, Seeded};

/// A bomb ends in an error, or in `Timeout` once the read's own deadline
/// passes: either way soon after it, however slow the machine's CPU is.
fn within_deadline(name: &str, bytes: &[u8]) {
    let started = fixture::work();
    let read = fixture::open_within(bytes, docx::WALL_CLOCK);
    let took = fixture::work() - started;
    assert!(
        matches!(
            read,
            Err(DocxError::Malformed | DocxError::TooLarge | DocxError::Timeout)
        ),
        "{name}: {:?}",
        read.map(|docx| docx.pages.len())
    );
    let bound = docx::WALL_CLOCK + docx::WALL_CLOCK / 2;
    assert!(took < bound, "{name} took {took:?}");
}

#[test]
fn docx_bombs_fall_back_within_deadline() {
    let filler = "a".repeat(20 << 20);
    let ratio = fixture::body(&format!("<w:p><w:r><w:t>{filler}</w:t></w:r></w:p>"));
    within_deadline("ratio", &fixture::with_document(&ratio, Method::Deflated));

    let mut declared = fixture::basic(Method::Deflated);
    fixture::declare_size(&mut declared, "word/document.xml", 1 << 30);
    within_deadline("declared size", &declared);

    let mut entities = String::from("<!ENTITY lol0 \"lol\">");
    for n in 1..10 {
        let inner = format!("&lol{};", n - 1).repeat(10);
        entities.push_str(&format!("<!ENTITY lol{n} \"{inner}\">"));
    }
    let laughs = format!(
        "<?xml version=\"1.0\"?><!DOCTYPE lolz [{entities}]><w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:body><w:p><w:r><w:t>&lol9;</w:t></w:r></w:p></w:body></w:document>"
    );
    within_deadline(
        "billion laughs",
        &fixture::with_document(&laughs, Method::Deflated),
    );

    let deep = fixture::body(&format!(
        "{}{}",
        "<w:customXml>".repeat(10_000),
        "</w:customXml>".repeat(10_000)
    ));
    within_deadline("depth", &fixture::with_document(&deep, Method::Stored));

    let wide = fixture::body(&format!(
        "<w:tbl><w:tr>{}</w:tr></w:tbl>",
        "<w:tc><w:p/></w:tc>".repeat(100_000)
    ));
    within_deadline("columns", &fixture::with_document(&wide, Method::Stored));

    let empty = fixture::body(&"<w:p/>".repeat(1_000_000));
    within_deadline(
        "paragraphs",
        &fixture::with_document(&empty, Method::Stored),
    );

    let cycle = r#"<w:styles xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:style w:type="paragraph" w:styleId="A"><w:basedOn w:val="B"/></w:style><w:style w:type="paragraph" w:styleId="B"><w:basedOn w:val="A"/></w:style></w:styles>"#;
    within_deadline(
        "basedOn cycle",
        &fixture::with_part("word/styles.xml", cycle.as_bytes(), Method::Deflated),
    );

    // A legacy .doc or a password-protected .docx is CFB.
    let mut cfb = vec![0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
    cfb.resize(4096, 0);
    assert_eq!(
        fixture::open(cfb.as_slice()).err(),
        Some(DocxError::Encrypted)
    );
}

#[test]
fn docx_mutations_never_panic() {
    let mut seeded = Seeded(0x5EED_D0C5);
    for method in [Method::Deflated, Method::Stored] {
        let basic = fixture::basic(method);
        for _ in 0..500 {
            let mut bytes = basic.clone();
            for _ in 0..1 + seeded.next() % 4 {
                let at = (seeded.next() % bytes.len() as u64) as usize;
                bytes[at] ^= 1 << (seeded.next() % 8);
            }
            let _ = fixture::open_within(bytes.as_slice(), docx::WALL_CLOCK);
        }
    }
}
