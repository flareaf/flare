//! Regression cases from the first review of the DOCX reader: the clock at
//! every inflate block, namespace declarations counted, a part read to its
//! end, complete image headers, numbering restarts and start overrides,
//! and simple fields within the nesting cap (docs/guidelines/text.md T7;
//! docs/guidelines/envelopes.md E1–E3; docs/guidelines/delivery.md
//! D11–D13).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::time::Duration;

use super::images::header;
use super::tests::{package, stored};
use super::xml::Xml;
use super::zip::{Count, Zip};
use super::{Borrowed, Budget, DocxError, WALL_CLOCK, open};
use crate::outcome::TextBlock;

#[test]
fn inflate_reads_the_clock_at_every_block() {
    let zip = stored(&[("a.xml", "x".repeat(200 * 1024))]);
    let budget = Budget::new(Duration::from_millis(200));
    let source = Borrowed(zip.as_slice());
    let mut opened = Zip::open(&source, &budget).unwrap();
    std::thread::sleep(Duration::from_millis(250));
    assert_eq!(
        opened.part("a.xml", 1 << 20, Count::Text).err(),
        Some(DocxError::Timeout)
    );
}

#[test]
fn namespace_declarations_count_toward_the_attribute_cap() {
    let budget = Budget::new(WALL_CLOCK);
    let declarations: String = (0..65)
        .map(|n| format!(" xmlns:p{n}=\"urn:{n}\""))
        .collect();
    let part = format!("<a{declarations}/>");
    let mut xml = Xml::new(part.as_bytes(), &budget).unwrap();
    assert_eq!(xml.root().err(), Some(DocxError::Malformed));
}

#[test]
fn a_part_is_read_through_its_end() {
    let budget = Budget::new(WALL_CLOCK);
    let end = |part: &str| -> Result<(), DocxError> {
        let mut xml = Xml::new(part.as_bytes(), &budget)?;
        let root = xml.root()?;
        xml.skip(&root)?;
        xml.end()
    };
    assert_eq!(end("<a/>\n<!-- after --><?pi after?>\r\n"), Ok(()));
    for bad in [
        "<a/><b/>",
        "<a/><!DOCTYPE a>",
        "<a/>words",
        "<a/></b>",
        "x<a/>",
    ] {
        assert_eq!(end(bad), Err(DocxError::Malformed), "{bad}");
    }
    // A document part with a second root after the first.
    let bytes = stored(&[
        ("[Content_Types].xml", types()),
        ("_rels/.rels", root_rels()),
        (
            "word/document.xml",
            format!(
                "<w:document xmlns:w=\"{W}\"><w:body/></w:document><w:document xmlns:w=\"{W}\"/>"
            ),
        ),
    ]);
    assert_eq!(open(bytes.as_slice()).err(), Some(DocxError::Malformed));
}

const W: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";

fn types() -> String {
    r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#.to_owned()
}

fn root_rels() -> String {
    r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="r" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#.to_owned()
}

#[test]
fn image_headers_are_whole() {
    let mut png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
    png.extend_from_slice(&[0, 0, 0, 2, 0, 0, 0, 3, 8, 2, 0, 0, 0]);
    let crc = rawzip::crc32(&png[12..29]);
    let mut whole = png.clone();
    whole.extend_from_slice(&crc.to_be_bytes());
    assert_eq!(header(&whole), Some(("image/png", 2, 3)));
    assert_eq!(
        header(&png[..24]),
        None,
        "dimensions without the rest of IHDR"
    );
    assert_eq!(header(&png), None, "no CRC");
    let mut wrong = whole.clone();
    wrong[32] ^= 1;
    assert_eq!(header(&wrong), None, "a wrong CRC");
    // SOF0 of one component: length 11.
    let sof = [0xFF, 0xD8, 0xFF, 0xC0, 0, 11, 8, 0, 3, 0, 2, 1, 1, 0x11, 0];
    assert_eq!(header(&sof), Some(("image/jpeg", 2, 3)));
    assert_eq!(header(&sof[..12]), None, "a segment cut short");
    let mut short = sof;
    short[5] = 7;
    assert_eq!(header(&short), None, "a length that holds no components");
    let mut gap = sof.to_vec();
    gap.insert(2, 0);
    assert_eq!(header(&gap), None, "junk between segments");
}

fn markers(body: &str, numbering: &str) -> Vec<String> {
    let docx = open(package(body, None, Some(numbering)).as_slice()).unwrap();
    docx.pages
        .iter()
        .flat_map(|page| page.blocks.iter())
        .filter_map(|block| match block {
            TextBlock::List { items, .. } => Some(items),
            _ => None,
        })
        .flatten()
        .filter_map(|item| item.marker.clone())
        .collect()
}

fn item(num: u32, level: u8) -> String {
    format!(
        r#"<w:p><w:pPr><w:numPr><w:ilvl w:val="{level}"/><w:numId w:val="{num}"/></w:numPr></w:pPr><w:r><w:t>x</w:t></w:r></w:p>"#
    )
}

#[test]
fn numbering_honors_restarts_and_start_overrides() {
    let levels = r#"<w:lvl w:ilvl="0"><w:numFmt w:val="decimal"/><w:lvlText w:val="%1."/></w:lvl><w:lvl w:ilvl="1"><w:numFmt w:val="lowerLetter"/><w:lvlText w:val="%1.(%2)"/><w:lvlRestart w:val="0"/></w:lvl>"#;
    let never = format!(
        r#"<w:abstractNum w:abstractNumId="0">{levels}</w:abstractNum><w:num w:numId="1"><w:abstractNumId w:val="0"/></w:num>"#
    );
    let body = [item(1, 0), item(1, 1), item(1, 0), item(1, 1)].concat();
    assert_eq!(markers(&body, &never), ["1.", "1.(a)", "2.", "2.(b)"]);

    let overridden = r#"<w:abstractNum w:abstractNumId="0"><w:lvl w:ilvl="0"><w:numFmt w:val="decimal"/><w:lvlText w:val="%1."/></w:lvl></w:abstractNum><w:num w:numId="1"><w:abstractNumId w:val="0"/><w:lvlOverride w:ilvl="0"><w:startOverride w:val="5"/><w:lvl w:ilvl="0"><w:numFmt w:val="upperRoman"/><w:lvlText w:val="%1)"/></w:lvl></w:lvlOverride></w:num>"#;
    let body = [item(1, 0), item(1, 0)].concat();
    assert_eq!(markers(&body, overridden), ["V)", "VI)"]);
}

#[test]
fn simple_fields_count_toward_the_nesting_cap() {
    let nested = |depth: usize| {
        format!(
            "<w:p>{}<w:r><w:t>x</w:t></w:r>{}</w:p>",
            "<w:fldSimple w:instr=\"DATE\">".repeat(depth),
            "</w:fldSimple>".repeat(depth)
        )
    };
    assert!(open(package(&nested(16), None, None).as_slice()).is_ok());
    assert_eq!(
        open(package(&nested(17), None, None).as_slice()).err(),
        Some(DocxError::Malformed)
    );
}

#[test]
fn an_expired_clock_on_input_reads_is_a_timeout() {
    let zip = stored(&[("a.xml", "x".to_owned())]);
    let spent = Budget::new(Duration::ZERO);
    std::thread::sleep(Duration::from_millis(2));
    let source = Borrowed(zip.as_slice());
    assert_eq!(Zip::open(&source, &spent).err(), Some(DocxError::Timeout));
}

#[test]
fn a_numbering_template_is_bounded_before_it_expands() {
    let template = format!("%1.{}", "%1".repeat(500_000));
    let numbering = format!(
        r#"<w:abstractNum w:abstractNumId="0"><w:lvl w:ilvl="0"><w:numFmt w:val="upperRoman"/><w:lvlText w:val="{template}"/></w:lvl></w:abstractNum><w:num w:numId="1"><w:abstractNumId w:val="0"/></w:num>"#
    );
    let body = item(1, 0).repeat(3_000);
    let started = std::time::Instant::now();
    let found = markers(&body, &numbering);
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(found.len(), 3_000);
    assert!(found.iter().all(|marker| marker.len() <= 32));
    assert!(found[0].starts_with("I.II"));
}

#[test]
fn an_undeclared_entity_is_malformed_and_never_joins_words() {
    let body = "<w:p><w:r><w:t>see https://exa&nothing;mple.com now</w:t></w:r></w:p>";
    assert_eq!(
        open(package(body, None, None).as_slice()).err(),
        Some(DocxError::Malformed)
    );
}

#[test]
fn simple_and_complex_fields_keep_their_own_frames() {
    let begin = r#"<w:r><w:fldChar w:fldCharType="begin"/></w:r>"#;
    let end = r#"<w:r><w:fldChar w:fldCharType="end"/></w:r>"#;
    let simple = |inner: &str| format!("<w:fldSimple w:instr=\"DATE\">{inner}</w:fldSimple>");
    let within = |inner: String| (0..8).fold(inner, |inner, _| simple(&inner));
    let read = |inner: &str| open(package(&format!("<w:p>{inner}</w:p>"), None, None).as_slice());
    // Eight complex fields inside eight simple ones: sixteen open at once.
    assert!(read(&within(format!("{}{}", begin.repeat(8), end.repeat(8)))).is_ok());
    // One more complex field makes seventeen.
    let deeper = within(format!("{}{}", begin.repeat(9), end.repeat(9)));
    assert_eq!(read(&deeper).err(), Some(DocxError::Malformed));
    // A complex end inside a simple field closes the wrong frame.
    assert_eq!(
        read(&format!("{begin}{}", simple(end))).err(),
        Some(DocxError::Malformed)
    );
    // A complex field left open inside a simple one is mismatched too.
    assert_eq!(read(&simple(begin)).err(), Some(DocxError::Malformed));
}
