//! Regression cases from the first review of the DOCX reader, through
//! `open` over whole packages: a page cut beside a multibyte space, notes
//! stopping when the pages are full, many linked runs, local headers that
//! disagree with the directory, DEFLATE data with bytes after its end,
//! targets T4 rejects as written, active parts behind passive
//! relationships, ambiguous relationships, and a table's head kept when
//! its rows fall back (docs/guidelines/text.md T4, T7;
//! docs/guidelines/envelopes.md E1–E3; docs/guidelines/delivery.md
//! D11–D13).

use std::cell::RefCell;
use std::io::Write;

use flare_core::document::Notice;
use flare_core::document::docx::{self, DocxError};
use flare_core::outcome::TextBlock;

use super::fixture::{self, Method, Spy};

fn text(docx: &docx::Docx) -> String {
    docx.pages.iter().map(|page| page.text.as_str()).collect()
}

#[test]
fn a_page_cut_lands_after_a_multibyte_space() {
    for space in ["\u{a0}", "\u{3000}", "\u{2003}"] {
        let words = format!("{}{space}{}", "a".repeat(8_000), "b".repeat(3_000));
        let body = fixture::body(&format!("<w:p><w:r><w:t>{words}</w:t></w:r></w:p>"));
        let docx = fixture::open(fixture::with_document(&body, Method::Stored).as_slice()).unwrap();
        assert!(docx.pages.len() >= 2);
        assert!(docx.pages[0].text.ends_with(space));
        assert_eq!(text(&docx), words);
    }
}

#[test]
fn notes_stop_when_the_pages_are_full() {
    let paragraphs = |cited: &str| -> Vec<u8> {
        let many: String = (0..3_000)
            .map(|n| {
                format!(
                    "<w:p><w:r><w:t>Paragraph {n} {}</w:t></w:r>{cited}</w:p>",
                    "y".repeat(800)
                )
            })
            .collect();
        fixture::with_document(&fixture::body(&many), Method::Stored)
    };
    // Citing a note costs nothing once the pages are full.
    let (_, base) = fixture::baseline(&paragraphs(""));
    let cited = paragraphs("<w:r><w:footnoteReference w:id=\"1\"/></w:r>");
    let docx = fixture::open_within(cited.as_slice(), base * 2)
        .unwrap_or_else(|error| panic!("{error:?} within twice {base:?}"));
    assert_eq!(docx.pages.len(), 256);
    assert!(docx.notices.contains(&Notice::Truncated));
    assert!(!text(&docx).contains("Delivered by the postman"));
}

#[test]
fn many_linked_runs_stay_bounded() {
    let runs: String = (0..20_000)
        .map(|n| {
            let bold = if n % 2 == 0 {
                "<w:rPr><w:b/></w:rPr>"
            } else {
                ""
            };
            format!("<w:r>{bold}<w:t>w</w:t></w:r>")
        })
        .collect();
    let body = fixture::body(&format!(
        "<w:p><w:hyperlink xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\" r:id=\"rIdLink\">{runs}</w:hyperlink></w:p>"
    ));
    let docx = fixture::open(fixture::with_document(&body, Method::Stored).as_slice()).unwrap();
    assert_eq!(text(&docx), "w".repeat(20_000));
    for page in &docx.pages {
        assert!(page.links.len() <= 20);
        assert!(
            page.links
                .iter()
                .all(|link| link.destination == "https://example.com/plan")
        );
    }
}

/// The offset of `name`'s local header.
fn local(zip: &[u8], name: &str) -> usize {
    let mut needle = b"PK\x03\x04".to_vec();
    needle.extend_from_slice(&[0; 26]);
    (0..zip.len() - 30)
        .find(|&at| {
            zip[at..at + 4] == needle[..4]
                && u16::from_le_bytes([zip[at + 26], zip[at + 27]]) as usize == name.len()
                && zip.get(at + 30..at + 30 + name.len()) == Some(name.as_bytes())
        })
        .unwrap()
}

#[test]
fn local_headers_must_agree_with_the_directory() {
    let basic = fixture::basic(Method::Deflated);
    let at = local(&basic, "word/styles.xml");
    let mut renamed = basic.clone();
    renamed[at + 30 + "word/".len()] = b'S';
    assert_eq!(
        fixture::open(renamed.as_slice()).err(),
        Some(DocxError::Malformed)
    );
    let mut stored = basic.clone();
    stored[at + 8] = 0;
    assert_eq!(
        fixture::open(stored.as_slice()).err(),
        Some(DocxError::Malformed)
    );
    let mut locked = basic;
    locked[at + 6] |= 1;
    assert_eq!(
        fixture::open(locked.as_slice()).err(),
        Some(DocxError::Malformed)
    );
}

#[test]
fn deflate_data_ends_where_its_stream_ends() {
    let mut parts = fixture::parts(fixture::DOCUMENT);
    let document = parts.remove(2);
    let mut out = Vec::new();
    let mut archive = rawzip::ZipArchiveWriter::new(&mut out);
    for (name, bytes) in std::iter::once(&document).chain(parts.iter()) {
        let (mut entry, config) = archive
            .new_file(name)
            .compression_method(rawzip::CompressionMethod::DEFLATE)
            .start()
            .unwrap();
        let encoder =
            flate2::write::DeflateEncoder::new(&mut entry, flate2::Compression::default());
        let mut writer = config.wrap(encoder);
        writer.write_all(bytes).unwrap();
        let (encoder, descriptor) = writer.finish().unwrap();
        let entry_data = encoder.finish().unwrap();
        if *name == "word/document.xml" {
            entry_data.write_all(&[0x5a; 4096]).unwrap();
        }
        entry.finish(descriptor).unwrap();
    }
    archive.finish().unwrap();
    assert_eq!(
        fixture::open(out.as_slice()).err(),
        Some(DocxError::Malformed)
    );
}

#[test]
fn only_targets_t4_accepts_as_written_become_links() {
    let split = "<w:p><w:r><w:t xml:space=\"preserve\">see https://exa</w:t></w:r><w:r><w:rPr><w:b/></w:rPr><w:t xml:space=\"preserve\">&#1;mple.com now</w:t></w:r></w:p>";
    let docx =
        fixture::open(fixture::with_document(&fixture::body(split), Method::Stored).as_slice())
            .unwrap();
    assert!(
        docx.pages.iter().all(|page| page.links.is_empty()),
        "{:?}",
        docx.pages[0].links
    );
    assert!(!text(&docx).contains("https://example.com"));
    let rels = fixture::DOCUMENT_RELS.replace(
        "Target=\"https://example.com/plan\"",
        "Target=\"https://exa&#1;mple.com/plan\"",
    );
    let bytes = fixture::with_part(
        "word/_rels/document.xml.rels",
        rels.as_bytes(),
        Method::Stored,
    );
    let docx = fixture::open(bytes.as_slice()).unwrap();
    let links: Vec<&str> = docx
        .pages
        .iter()
        .flat_map(|page| page.links.iter().map(|link| link.destination.as_str()))
        .collect();
    assert_eq!(links, ["https://example.org/raw"]);
}

#[test]
fn active_parts_are_never_read_through_passive_relationships() {
    let rels = fixture::DOCUMENT_RELS
        .replace("Target=\"styles.xml\"", "Target=\"vbaProject.bin\"")
        .replace(
            "Target=\"media/image1.png\"",
            "Target=\"embeddings/oleObject1.bin\"",
        );
    let mut parts = vec![
        ("word/vbaProject.bin", b"<w:styles/> macro".to_vec()),
        ("word/embeddings/oleObject1.bin", fixture::tiny_png()),
    ];
    parts.extend(fixture::parts(fixture::DOCUMENT));
    parts.retain(|(name, _)| *name != "word/_rels/document.xml.rels");
    parts.push(("word/_rels/document.xml.rels", rels.into_bytes()));
    let mut seeded = fixture::Seeded(11);
    parts.push((
        "customXml/item1.xml",
        (0..96 * 1024).map(|_| seeded.next() as u8).collect(),
    ));
    let bytes = fixture::package(&parts, Method::Deflated);
    let spy = Spy {
        bytes: bytes.clone(),
        reads: RefCell::new(Vec::new()),
    };
    let docx = fixture::open(&spy).unwrap();
    let never: Vec<(String, u64, u64)> = fixture::entry_ranges(&bytes)
        .into_iter()
        .filter(|(name, ..)| name.ends_with(".bin"))
        .collect();
    for (start, end) in spy.reads.borrow().iter() {
        for (name, from, to) in &never {
            assert!(!(start < to && from < end), "read {start}..{end} of {name}");
        }
    }
    assert!(
        docx.pages
            .iter()
            .flat_map(|page| page.blocks.iter())
            .all(|block| !matches!(block, TextBlock::Image { image: Some(_), .. }))
    );
}

#[test]
fn relationships_name_one_main_part_and_each_id_once() {
    let twice = fixture::RELS.replace(
        "</Relationships>",
        "<Relationship Id=\"rId9\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"word/document.xml\"/></Relationships>",
    );
    let bytes = fixture::with_part("_rels/.rels", twice.as_bytes(), Method::Deflated);
    assert_eq!(
        fixture::open(bytes.as_slice()).err(),
        Some(DocxError::Malformed)
    );
    let duplicate = fixture::DOCUMENT_RELS.replace("Id=\"rIdNumbering\"", "Id=\"rIdStyles\"");
    let bytes = fixture::with_part(
        "word/_rels/document.xml.rels",
        duplicate.as_bytes(),
        Method::Deflated,
    );
    assert_eq!(
        fixture::open(bytes.as_slice()).err(),
        Some(DocxError::Malformed)
    );
}

#[test]
fn a_table_keeps_its_head_when_its_rows_fall_back() {
    let head = "<w:tr><w:trPr><w:tblHeader/></w:trPr><w:tc><w:p><w:r><w:t>Column head</w:t></w:r></w:p></w:tc></w:tr>";
    let rows: String = (0..2)
        .map(|n| {
            format!(
                "<w:tr><w:tc><w:p><w:r><w:t>row {n} {}</w:t></w:r></w:p></w:tc></w:tr>",
                "z ".repeat(5_000)
            )
        })
        .collect();
    let body = fixture::body(&format!("<w:tbl>{head}{rows}</w:tbl>"));
    let docx = fixture::open(fixture::with_document(&body, Method::Stored).as_slice()).unwrap();
    let all = text(&docx);
    assert_eq!(all.matches("Column head").count(), 1);
    assert!(all.find("Column head") < all.find("row 0"));
}

/// The UTF-16 text of each link on each page.
fn linked(docx: &docx::Docx) -> Vec<(String, String)> {
    docx.pages
        .iter()
        .flat_map(|page| {
            let units: Vec<u16> = page.text.encode_utf16().collect();
            page.links.iter().map(move |link| {
                let words =
                    String::from_utf16_lossy(&units[link.start as usize..link.end as usize]);
                (words, link.destination.clone())
            })
        })
        .collect()
}

#[test]
fn text_past_the_span_cap_never_joins_a_link() {
    let rels = fixture::DOCUMENT_RELS.replace(
        "</Relationships>",
        "<Relationship Id=\"rIdOther\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink\" Target=\"https://example.net/other\" TargetMode=\"External\"/></Relationships>",
    );
    let runs: String = (0..4_094)
        .map(|n| {
            let bold = if n % 2 == 0 {
                "<w:rPr><w:b/></w:rPr>"
            } else {
                ""
            };
            format!("<w:r>{bold}<w:t>w</w:t></w:r>")
        })
        .collect();
    let r = "xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\"";
    for after in [
        "<w:r><w:t>TAIL</w:t></w:r>".to_owned(),
        format!("<w:hyperlink {r} r:id=\"rIdOther\"><w:r><w:t>OTHER</w:t></w:r></w:hyperlink>"),
    ] {
        let body = fixture::body(&format!(
            "<w:p>{runs}<w:hyperlink {r} r:id=\"rIdLink\"><w:r><w:t>L</w:t></w:r></w:hyperlink>{after}</w:p>"
        ));
        let mut parts = fixture::parts(&body);
        parts.retain(|(name, _)| *name != "word/_rels/document.xml.rels");
        parts.push(("word/_rels/document.xml.rels", rels.clone().into_bytes()));
        let docx = fixture::open(fixture::package(&parts, Method::Stored).as_slice()).unwrap();
        assert_eq!(
            linked(&docx),
            [("L".to_owned(), "https://example.com/plan".to_owned())]
        );
        assert!(text(&docx).ends_with("TAIL") || text(&docx).ends_with("OTHER"));
    }
}

#[test]
fn a_word_a_page_cut_splits_is_never_a_link() {
    let address = format!("https://example.com/{}", "q".repeat(9_000));
    let body = fixture::body(&format!("<w:p><w:r><w:t>word {address}</w:t></w:r></w:p>"));
    let docx = fixture::open(fixture::with_document(&body, Method::Stored).as_slice()).unwrap();
    assert!(docx.pages.len() >= 2);
    assert!(linked(&docx).is_empty(), "{:?}", linked(&docx));
    // A named hyperlink split by the same cut is still the one link.
    let r = "xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\"";
    let label = "z".repeat(9_000);
    let body = fixture::body(&format!(
        "<w:p><w:hyperlink {r} r:id=\"rIdLink\"><w:r><w:t>{label}</w:t></w:r></w:hyperlink></w:p>"
    ));
    let docx = fixture::open(fixture::with_document(&body, Method::Stored).as_slice()).unwrap();
    let links = linked(&docx);
    assert_eq!(links.len(), 2);
    assert!(links.iter().all(|(_, to)| to == "https://example.com/plan"));
    assert_eq!(
        links
            .iter()
            .map(|(words, _)| words.as_str())
            .collect::<String>(),
        label
    );
}

#[test]
fn a_near_cap_paragraph_is_cut_in_time() {
    let paragraph = |runs: usize| {
        let run = format!("<w:r><w:t>{}</w:t></w:r>", "ab ".repeat(333_000));
        let body = fixture::body(&format!("<w:p>{}</w:p>", run.repeat(runs)));
        fixture::with_document(&body, Method::Stored)
    };
    // The cuts copy only each page: twice the words under the page cap
    // cost about twice the work, not four times.
    let (one, base) = fixture::least(&paragraph(1), 3);
    let (two, twice) = fixture::least(&paragraph(2), 3);
    assert!(one.pages.len() > 100 && two.pages.len() > 2 * one.pages.len() - 8);
    assert!(
        twice < base * 3,
        "{twice:?} for twice the words of {base:?}"
    );
    // Near the caps it stops at the last page, the rest left out, within
    // the work its share of the words costs.
    let near = fixture::open_within(paragraph(8).as_slice(), base * 8)
        .unwrap_or_else(|error| panic!("{error:?} within eight times {base:?}"));
    assert_eq!(near.pages.len(), 256);
    assert!(near.notices.contains(&Notice::Truncated));
}
