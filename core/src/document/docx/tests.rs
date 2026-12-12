//! Unit cases of the DOCX reader: style and numbering cycles, Roman and
//! letter markers, entry names, the Strict namespace, field results and
//! the XML bounds (docs/guidelines/text.md T7; docs/guidelines/envelopes.md
//! E1–E3; docs/guidelines/delivery.md D11–D13).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::Write;

use super::numbering::format_number;
use super::xml::{Ev, Ns, Xml};
use super::{Budget, DocxError, WALL_CLOCK, open};
use crate::outcome::TextBlock;

const W: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";

pub(super) fn stored(parts: &[(&str, String)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut archive = rawzip::ZipArchiveWriter::new(&mut out);
    for (name, text) in parts {
        let (mut entry, config) = archive.new_file(name).start().unwrap();
        let mut writer = config.wrap(&mut entry);
        writer.write_all(text.as_bytes()).unwrap();
        let (_, descriptor) = writer.finish().unwrap();
        entry.finish(descriptor).unwrap();
    }
    archive.finish().unwrap();
    out
}

/// A package of `body`, with `styles` and `numbering` when given.
pub(super) fn package(body: &str, styles: Option<&str>, numbering: Option<&str>) -> Vec<u8> {
    let types = r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/><Override PartName="/word/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml"/><Override PartName="/word/numbering.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.numbering+xml"/></Types>"#;
    let root = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="r" Type="http://purl.oclc.org/ooxml/officeDocument/relationships/officeDocument" Target="/word/document.xml"/></Relationships>"#;
    let rels = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="s" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/><Relationship Id="n" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/numbering" Target="numbering.xml"/></Relationships>"#;
    let mut parts = vec![
        ("[Content_Types].xml", types.to_owned()),
        ("_rels/.rels", root.to_owned()),
        ("word/_rels/document.xml.rels", rels.to_owned()),
        (
            "word/document.xml",
            format!(r#"<w:document xmlns:w="{W}"><w:body>{body}</w:body></w:document>"#),
        ),
    ];
    if let Some(styles) = styles {
        parts.push((
            "word/styles.xml",
            format!(r#"<w:styles xmlns:w="{W}">{styles}</w:styles>"#),
        ));
    }
    if let Some(numbering) = numbering {
        parts.push((
            "word/numbering.xml",
            format!(r#"<w:numbering xmlns:w="{W}">{numbering}</w:numbering>"#),
        ));
    }
    stored(&parts)
}

fn texts(bytes: &[u8]) -> Result<Vec<String>, DocxError> {
    open(bytes).map(|docx| docx.pages.into_iter().map(|page| page.text).collect())
}

#[test]
fn a_based_on_cycle_or_overlong_chain_is_malformed() {
    let cycle = r#"<w:style w:styleId="A"><w:basedOn w:val="B"/></w:style><w:style w:styleId="B"><w:basedOn w:val="A"/></w:style>"#;
    let p = "<w:p><w:r><w:t>x</w:t></w:r></w:p>";
    assert_eq!(
        open(package(p, Some(cycle), None).as_slice()).err(),
        Some(DocxError::Malformed)
    );
    let chain: String = (0..20)
        .map(|n| {
            format!(
                r#"<w:style w:styleId="S{n}"><w:basedOn w:val="S{}"/></w:style>"#,
                n + 1
            )
        })
        .collect();
    assert_eq!(
        open(package(p, Some(&chain), None).as_slice()).err(),
        Some(DocxError::Malformed)
    );
    let short: String = (0..5)
        .map(|n| {
            format!(
                r#"<w:style w:styleId="S{n}"><w:basedOn w:val="S{}"/></w:style>"#,
                n + 1
            )
        })
        .collect();
    assert!(open(package(p, Some(&short), None).as_slice()).is_ok());
}

#[test]
fn a_numbering_link_cycle_ends() {
    let styles = r#"<w:style w:type="numbering" w:styleId="L0"><w:pPr><w:numPr><w:numId w:val="1"/></w:numPr></w:pPr></w:style><w:style w:type="numbering" w:styleId="L1"><w:pPr><w:numPr><w:numId w:val="2"/></w:numPr></w:pPr></w:style>"#;
    let numbering = r#"<w:abstractNum w:abstractNumId="0"><w:numStyleLink w:val="L1"/></w:abstractNum><w:abstractNum w:abstractNumId="1"><w:numStyleLink w:val="L0"/></w:abstractNum><w:num w:numId="1"><w:abstractNumId w:val="0"/></w:num><w:num w:numId="2"><w:abstractNumId w:val="1"/></w:num>"#;
    let p = r#"<w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="1"/></w:numPr></w:pPr><w:r><w:t>x</w:t></w:r></w:p>"#;
    assert_eq!(
        open(package(p, Some(styles), Some(numbering)).as_slice()).err(),
        Some(DocxError::Malformed)
    );
}

#[test]
fn markers_read_as_written() {
    assert_eq!(format_number(4, "lowerRoman"), "iv");
    assert_eq!(format_number(1994, "upperRoman"), "MCMXCIV");
    assert_eq!(format_number(4000, "upperRoman"), "4000");
    assert_eq!(format_number(2, "lowerLetter"), "b");
    assert_eq!(format_number(27, "lowerLetter"), "aa");
    assert_eq!(format_number(28, "upperLetter"), "BB");
    assert_eq!(format_number(7, "decimalZero"), "07");
    assert_eq!(format_number(7, "chineseCounting"), "7");
    let numbering = r#"<w:abstractNum w:abstractNumId="0"><w:lvl w:ilvl="0"><w:start w:val="3"/><w:numFmt w:val="decimal"/><w:lvlText w:val="%1."/></w:lvl><w:lvl w:ilvl="1"><w:numFmt w:val="lowerLetter"/><w:lvlText w:val="%1.(%2)"/></w:lvl></w:abstractNum><w:num w:numId="1"><w:abstractNumId w:val="0"/></w:num>"#;
    let item = |level: u8| {
        format!(
            r#"<w:p><w:pPr><w:numPr><w:ilvl w:val="{level}"/><w:numId w:val="1"/></w:numPr></w:pPr><w:r><w:t>x</w:t></w:r></w:p>"#
        )
    };
    let body = [item(0), item(1), item(1), item(0), item(1)].concat();
    let docx = open(package(&body, None, Some(numbering)).as_slice()).unwrap();
    let TextBlock::List {
        items,
        ordered: true,
    } = &docx.pages[0].blocks[0]
    else {
        panic!("{:?}", docx.pages[0].blocks);
    };
    let markers: Vec<&str> = items
        .iter()
        .filter_map(|item| item.marker.as_deref())
        .collect();
    assert_eq!(markers, ["3.", "3.(a)", "3.(b)", "4.", "4.(a)"]);
}

#[test]
fn entry_names_are_checked() {
    use super::zip::check_name;
    assert!(check_name(b"word/document.xml"));
    assert!(check_name(b"[Content_Types].xml"));
    for bad in [
        &b"../evil.xml"[..],
        b"word/../../x",
        b"/word/document.xml",
        b"word\\document.xml",
        b"a\0b",
        b"\xff.xml",
        b"",
    ] {
        assert!(!check_name(bad), "{bad:?}");
    }
    assert!(!check_name("a".repeat(513).as_bytes()));
}

#[test]
fn strict_and_transitional_read_alike() {
    let budget = Budget::new(WALL_CLOCK);
    for uri in [W, "http://purl.oclc.org/ooxml/wordprocessingml/main"] {
        let part = format!(r#"<w:document xmlns:w="{uri}" xmlns:x="{uri}"><x:body/></w:document>"#);
        let mut xml = Xml::new(part.as_bytes(), &budget).unwrap();
        let root = xml.root().unwrap();
        assert!(root.is(Ns::W, "document"));
        let Ev::Open(body) = xml.next().unwrap() else {
            panic!("an element");
        };
        assert!(body.is(Ns::W, "body"));
    }
}

#[test]
fn fields_show_their_cached_result_only() {
    let run = |inner: &str| format!("<w:r>{inner}</w:r>");
    let field = |instr: &str, result: &str| {
        [
            run(r#"<w:fldChar w:fldCharType="begin"/>"#),
            run(&format!(
                "<w:instrText>{instr}</w:instrText><w:t>also hidden</w:t>"
            )),
            run(r#"<w:fldChar w:fldCharType="separate"/>"#),
            run(&format!("<w:t>{result}</w:t>")),
            run(r#"<w:fldChar w:fldCharType="end"/>"#),
        ]
        .concat()
    };
    let body = format!(
        r#"<w:p>{}<w:fldSimple w:instr="DATE"><w:r><w:t> simple</w:t></w:r></w:fldSimple></w:p>"#,
        field("HYPERLINK \"https://evil.example\"", "shown")
    );
    let pages = texts(&package(&body, None, None)).unwrap();
    assert_eq!(pages, ["shown simple"]);
    let nested = format!(
        "<w:p>{}{}</w:p>",
        run(r#"<w:fldChar w:fldCharType="begin"/>"#).repeat(17),
        run("<w:t>x</w:t>")
    );
    assert_eq!(
        texts(&package(&nested, None, None)).err(),
        Some(DocxError::Malformed)
    );
}

#[test]
fn xml_bounds_hold() {
    let budget = Budget::new(WALL_CLOCK);
    let read_all = |part: &str| -> Result<String, DocxError> {
        let mut xml = Xml::new(part.as_bytes(), &budget)?;
        let mut text = String::new();
        loop {
            match xml.next()? {
                Ev::Text(t) => text.push_str(&t),
                Ev::End => return Ok(text),
                _ => {}
            }
        }
    };
    // Decoded as written, control characters too: T2 cleans whole words.
    assert_eq!(
        read_all("<a>x &amp; &#65;&#x42;&#1;\u{7}y</a>"),
        Ok("x & AB\u{1}\u{7}y".to_owned())
    );
    // An entity no DTD may declare here is malformed, never deleted.
    assert_eq!(read_all("<a>x&unknown;y</a>"), Err(DocxError::Malformed));
    assert_eq!(read_all("<!DOCTYPE a><a/>"), Err(DocxError::Malformed));
    assert_eq!(
        read_all(&format!("{}{}", "<a>".repeat(257), "</a>".repeat(257))),
        Err(DocxError::Malformed)
    );
    assert!(read_all(&format!("{}{}", "<a>".repeat(256), "</a>".repeat(256))).is_ok());
    let attrs: String = (0..65).map(|n| format!(" a{n}=\"1\"")).collect();
    assert_eq!(read_all(&format!("<a{attrs}/>")), Err(DocxError::Malformed));
    assert_eq!(
        read_all(&format!("<a>{}</a>", "x".repeat((1 << 20) + 1))),
        Err(DocxError::TooLarge)
    );
    assert_eq!(read_all("<a><b></a>"), Err(DocxError::Malformed));
    assert_eq!(read_all("<?pi ignored?><a>kept</a>"), Ok("kept".to_owned()));
}
