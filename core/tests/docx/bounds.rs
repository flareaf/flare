//! Regression cases from the third review of the DOCX reader, through
//! `open` over whole packages: style ids too long to name a style, nested
//! tables flattened once, generated list markers never scanned for an
//! address, and pictures in table cells taking no image slot
//! (docs/guidelines/text.md T4, T7; docs/guidelines/envelopes.md E1–E3;
//! docs/guidelines/delivery.md D11–D13).

use flare_core::document::Notice;
use flare_core::document::docx::Docx;
use flare_core::outcome::TextBlock;

use super::fixture::{self, Method};

const W: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";

/// A document element declaring every namespace a picture needs.
fn document(blocks: &str) -> String {
    format!(
        "<w:document xmlns:w=\"{W}\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\" xmlns:wp=\"http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing\" xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" xmlns:pic=\"http://schemas.openxmlformats.org/drawingml/2006/picture\"><w:body>{blocks}</w:body></w:document>"
    )
}

/// The basic package with its document and the named parts replaced.
fn with(blocks: &str, replaced: &[(&str, String)]) -> Vec<u8> {
    let mut parts = fixture::parts(fixture::DOCUMENT);
    parts[2].1 = document(blocks).into_bytes();
    for (name, bytes) in replaced {
        if let Some(part) = parts.iter_mut().find(|(n, _)| n == name) {
            part.1 = bytes.clone().into_bytes();
        }
    }
    fixture::package(&parts, Method::Stored)
}

fn all_text(docx: &Docx) -> String {
    docx.pages.iter().map(|page| page.text.as_str()).collect()
}

fn links(docx: &Docx) -> usize {
    docx.pages.iter().map(|page| page.links.len()).sum()
}

fn cell(inner: &str) -> String {
    format!("<w:tc>{inner}</w:tc>")
}

fn para(text: &str) -> String {
    format!("<w:p><w:r><w:t>{text}</w:t></w:r></w:p>")
}

fn table(rows: &[&[String]]) -> String {
    let rows: String = rows
        .iter()
        .map(|cells| format!("<w:tr>{}</w:tr>", cells.concat()))
        .collect();
    format!("<w:tbl>{rows}</w:tbl>")
}

#[test]
fn a_style_id_too_long_to_name_a_style_costs_nothing_per_paragraph() {
    let long = "S".repeat((4 << 20) - 4096);
    let styles = format!(
        "<w:styles xmlns:w=\"{W}\"><w:style w:type=\"paragraph\" w:default=\"1\" w:styleId=\"{long}\"><w:name w:val=\"heading 1\"/></w:style><w:style w:type=\"numbering\" w:styleId=\"L\"><w:pPr><w:numPr><w:numId w:val=\"1\"/></w:numPr></w:pPr></w:style></w:styles>"
    );
    let numbering = format!(
        "<w:numbering xmlns:w=\"{W}\"><w:abstractNum w:abstractNumId=\"0\"><w:numStyleLink w:val=\"{long}\"/></w:abstractNum><w:num w:numId=\"1\"><w:abstractNumId w:val=\"0\"/></w:num></w:numbering>"
    );
    let item = "<w:p><w:pPr><w:numPr><w:ilvl w:val=\"0\"/><w:numId w:val=\"1\"/></w:numPr></w:pPr><w:r><w:t>i</w:t></w:r></w:p>";
    let blocks = format!("{}{}", para("p").repeat(5_000), item.repeat(5_000));
    let parts = [
        ("word/styles.xml", styles),
        ("word/numbering.xml", numbering),
    ];
    // The paragraphs under the basic package's styles, and the long ids
    // read once under one item: the whole costs no more than both, so the
    // ids cost nothing per paragraph.
    let (_, paragraphs) = fixture::baseline(&with(&blocks, &[]));
    let (_, ids) = fixture::baseline(&with(item, &parts));
    let base = paragraphs + ids;
    let docx = fixture::open_within(with(&blocks, &parts).as_slice(), base * 2)
        .unwrap_or_else(|error| panic!("{error:?} within twice {base:?}"));
    // The long id names nothing: no paragraph became a heading.
    assert!(docx.outline.is_empty());
    assert!(all_text(&docx).starts_with("p\n\np"));
}

#[test]
fn nested_tables_are_written_once_in_document_order() {
    let inner = table(&[
        &[cell(&para("p")), cell(&para("q"))],
        &[cell(&para("r")), cell(&para("s"))],
    ]);
    let nested = table(&[
        &[cell(&para("x")), cell(&inner)],
        &[cell(&para("y")), cell(&para("z"))],
    ]);
    let outer = table(&[&[cell(&format!("{}{nested}", para("top")))]]);
    let docx = fixture::open(with(&outer, &[]).as_slice()).unwrap();
    assert_eq!(all_text(&docx), "top\nx\tp q r s\ny\tz");

    // A large inner cell many tables deep is copied once: as deep, it
    // costs what it costs in one table.
    let words = format!("<w:r><w:t>{}</w:t></w:r>", "ab ".repeat(300_000));
    let nest = |depth: usize| {
        let deep = (0..depth).fold(format!("<w:p>{}</w:p>", words.repeat(6)), |inner, _| {
            table(&[&[cell(&inner)]])
        });
        with(&deep, &[])
    };
    let (_, base) = fixture::baseline(&nest(1));
    let docx = fixture::open_within(nest(80).as_slice(), base * 2)
        .unwrap_or_else(|error| panic!("{error:?} within twice {base:?}"));
    assert_eq!(docx.pages.len(), 256);
    assert!(docx.notices.contains(&Notice::Truncated));
}

#[test]
fn a_generated_marker_is_never_an_address() {
    // Cleaning drops the control character T4 would refuse as written.
    let numbering = format!(
        "<w:numbering xmlns:w=\"{W}\"><w:abstractNum w:abstractNumId=\"0\"><w:lvl w:ilvl=\"0\"><w:numFmt w:val=\"decimal\"/><w:lvlText w:val=\"https://exa\u{7}mple.com/%1\"/></w:lvl></w:abstractNum><w:num w:numId=\"1\"><w:abstractNumId w:val=\"0\"/></w:num></w:numbering>"
    );
    let numbered = |heading: &str| {
        format!(
            "<w:p><w:pPr>{heading}<w:numPr><w:ilvl w:val=\"0\"/><w:numId w:val=\"1\"/></w:numPr></w:pPr><w:r><w:t>Intro</w:t></w:r></w:p>"
        )
    };
    let blocks = format!(
        "{}{}",
        numbered("<w:outlineLvl w:val=\"0\"/>"),
        table(&[
            &[cell(&numbered(""))],
            &[cell(&table(&[&[cell(&numbered(""))]]))]
        ])
    );
    let docx =
        fixture::open(with(&blocks, &[("word/numbering.xml", numbering)]).as_slice()).unwrap();
    let text = all_text(&docx);
    assert!(text.starts_with("https://example.com/1 Intro"), "{text}");
    assert!(text.contains("https://example.com/2 Intro"), "{text}");
    assert!(text.contains("https://example.com/3 Intro"), "{text}");
    assert_eq!(links(&docx), 0);
}

#[test]
fn pictures_in_table_cells_take_no_image_slot() {
    let picture = "<w:p><w:r><w:drawing><wp:inline><wp:extent cx=\"95250\" cy=\"95250\"/><wp:docPr id=\"1\" name=\"Picture\" descr=\"dot\"/><a:graphic><a:graphicData uri=\"http://schemas.openxmlformats.org/drawingml/2006/picture\"><pic:pic><pic:blipFill><a:blip r:embed=\"rIdImage\"/></pic:blipFill></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p>";
    let row = [cell(&format!("{}{picture}", para("c")))];
    let rows: Vec<&[String]> = (0..100).map(|_| &row[..]).collect();
    let blocks = format!("{}{picture}", table(&rows));
    let docx = fixture::open(with(&blocks, &[]).as_slice()).unwrap();
    assert!(docx.notices.contains(&Notice::Omitted));
    let shown: Vec<_> = docx
        .pages
        .iter()
        .flat_map(|page| &page.blocks)
        .filter_map(|block| match block {
            TextBlock::Image { image, .. } => Some(*image),
            _ => None,
        })
        .collect();
    assert_eq!(shown, [Some(0)]);
}
