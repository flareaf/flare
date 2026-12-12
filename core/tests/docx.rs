//! The DOCX reader through `open` over an in-memory file: what it maps,
//! what it never reads, and every bomb ending in an error within the
//! deadline (docs/guidelines/text.md T7; docs/guidelines/envelopes.md
//! E1–E3; docs/guidelines/delivery.md D11–D13).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "docx/bombs.rs"]
mod bombs;
#[path = "docx/bounds.rs"]
mod bounds;
#[path = "docx/fixture.rs"]
mod fixture;
#[path = "docx/review.rs"]
mod review;

use std::cell::RefCell;

use fixture::{Method, Seeded, Spy};
use flare_core::document::Notice;
use flare_core::document::docx::{self, Docx, DocxPage};
use flare_core::outcome::{Omitted, TextBlock, TextRun};

fn words(page: &DocxPage, runs: &[TextRun]) -> String {
    let units: Vec<u16> = page.text.encode_utf16().collect();
    runs.iter()
        .map(|run| String::from_utf16_lossy(&units[run.start as usize..run.end as usize]))
        .collect()
}

fn all_blocks(docx: &Docx) -> Vec<(&DocxPage, &TextBlock)> {
    docx.pages
        .iter()
        .flat_map(|page| page.blocks.iter().map(move |block| (page, block)))
        .collect()
}

#[test]
fn docx_maps_headings_lists_tables_and_links() {
    for method in [Method::Deflated, Method::Stored] {
        let docx = fixture::open(fixture::basic(method).as_slice()).unwrap();
        assert_eq!(docx.title.as_deref(), Some("Delivery terms"));
        let outline: Vec<(u8, &str)> = docx
            .outline
            .iter()
            .map(|entry| (entry.level, entry.text.as_str()))
            .collect();
        assert_eq!(
            outline,
            [
                (1, "Delivery terms"),
                (1, "Clauses"),
                (2, "Schedules"),
                (2, "Notes")
            ]
        );
        let blocks = all_blocks(&docx);
        // Strong and emphasis, a false toggle over a bold style, code.
        let (page, TextBlock::Paragraph { runs }) = blocks[1] else {
            panic!("a paragraph: {:?}", blocks[1].1);
        };
        let styled: Vec<(String, bool, bool, bool)> = runs
            .iter()
            .map(|run| {
                (
                    words(page, std::slice::from_ref(run)),
                    run.strong,
                    run.emphasis,
                    run.code,
                )
            })
            .collect();
        assert!(styled.contains(&("strong".into(), true, false, false)));
        assert!(styled.contains(&("emphasis".into(), false, true, false)));
        assert!(
            styled
                .iter()
                .any(|(text, strong, ..)| text.contains("not bold") && !strong)
        );
        assert!(styled.contains(&("code()".into(), false, false, true)));
        assert!(page.text.contains("[1]"));
        // Markers as written: 3.(b), Roman, a bullet.
        let markers: Vec<(Option<u8>, String)> = blocks
            .iter()
            .filter_map(|(_, block)| match block {
                TextBlock::List { items, .. } => Some(items),
                _ => None,
            })
            .flatten()
            .map(|item| (item.depth, item.marker.clone().unwrap_or_default()))
            .collect();
        for expected in [
            "1.", "2.", "3.", "3.(a)", "3.(b)", "i.", "ii.", "iii.", "iv.", "•", "[1]",
        ] {
            assert!(
                markers.iter().any(|(_, m)| m == expected),
                "{expected} in {markers:?}"
            );
        }
        assert!(markers.contains(&(Some(1), "3.(b)".into())));
        assert!(
            blocks
                .iter()
                .any(|(_, block)| matches!(block, TextBlock::Quote { .. }))
        );
        let code = blocks.iter().find_map(|(page, block)| match block {
            TextBlock::Code {
                start,
                end,
                language: None,
            } => Some(String::from_utf16_lossy(
                &page.text.encode_utf16().collect::<Vec<_>>()[*start as usize..*end as usize],
            )),
            _ => None,
        });
        assert_eq!(code.as_deref(), Some("fn rule() -> bool {\n    true\n}"));
        // A table: its header row, a span, a merged cell left empty.
        let (page, TextBlock::Table { header, rows }) = blocks
            .iter()
            .find(|(_, block)| matches!(block, TextBlock::Table { .. }))
            .copied()
            .unwrap()
        else {
            unreachable!()
        };
        assert_eq!(*header, 1);
        let cells: Vec<Vec<String>> = rows
            .iter()
            .map(|row| {
                row.cells
                    .iter()
                    .map(|cell| words(page, &cell.runs))
                    .collect()
            })
            .collect();
        assert_eq!(
            cells,
            [
                vec!["Item", "Qty", "Note"],
                vec!["Apples", "3", "Fresh"],
                vec!["Total", ""]
            ]
        );
        assert_eq!(rows[2].cells[0].span, Some(1));
        assert!(
            page.text
                .contains("Item\tQty\tNote\nApples\t3\tFresh\nTotal\t")
        );
        // Links: the named external one and an address in the text; the
        // anchor and the script are plain words.
        let links: Vec<&str> = docx
            .pages
            .iter()
            .flat_map(|page| page.links.iter().map(|link| link.destination.as_str()))
            .collect();
        assert_eq!(
            links,
            ["https://example.com/plan", "https://example.org/raw"]
        );
        let text: String = docx.pages.iter().map(|page| page.text.as_str()).collect();
        for absent in [
            "javascript",
            "evil.example",
            "INCLUDEPICTURE",
            "deleted",
            "merged away",
        ] {
            assert!(!text.contains(absent), "{absent}");
        }
        for present in [
            "the plan",
            "top",
            "a script",
            "cached result",
            "inserted",
            "مرحبا",
        ] {
            assert!(text.contains(present), "{present}");
        }
        // The picture with its alt text; the equation omitted.
        assert!(blocks.iter().any(|(page, block)| matches!(block,
            TextBlock::Image { image: Some(0), width: Some(10), height: Some(10), alt: Some(alt) }
                if words(page, alt) == "A red dot")));
        assert!(blocks.iter().any(|(_, block)| matches!(
            block,
            TextBlock::Omitted {
                what: Omitted::Equation
            }
        )));
        assert_eq!(
            docx.notices,
            [
                Notice::TrackedChanges,
                Notice::Comments,
                Notice::Macros,
                Notice::Omitted
            ]
        );
        let image = docx::image(fixture::basic(method).as_slice(), 0)
            .unwrap()
            .unwrap();
        assert_eq!(
            (image.media_type, image.bytes.as_slice()),
            ("image/png", fixture::tiny_png().as_slice())
        );
        assert!(
            docx::image(fixture::basic(method).as_slice(), 1)
                .unwrap()
                .is_none()
        );
    }

    let strict =
        fixture::open(fixture::with_document(fixture::STRICT, Method::Deflated).as_slice())
            .unwrap();
    assert_eq!(strict.title.as_deref(), Some("Strict heading"));
    assert!(matches!(&strict.pages[0].blocks[1], TextBlock::Paragraph { runs } if runs[0].strong));
}

#[test]
fn docx_pages_cut_tables_and_say_what_is_left_out() {
    let row = |n: usize| {
        format!(
            "<w:tr><w:tc><w:p><w:r><w:t>row {n} {}</w:t></w:r></w:p></w:tc></w:tr>",
            "x".repeat(200)
        )
    };
    let head = "<w:tr><w:trPr><w:tblHeader/></w:trPr><w:tc><w:p><w:r><w:t>Head</w:t></w:r></w:p></w:tc></w:tr>";
    let rows: String = (0..100).map(row).collect();
    let docx = fixture::open(
        fixture::with_document(
            &fixture::body(&format!("<w:tbl>{head}{rows}</w:tbl>")),
            Method::Deflated,
        )
        .as_slice(),
    )
    .unwrap();
    assert!(docx.pages.len() > 1);
    for page in &docx.pages {
        assert!(page.text.len() <= 8192);
        assert!(page.text.starts_with("Head\nrow "), "the head repeats");
    }
    let many: String = (0..3000)
        .map(|n| {
            format!(
                "<w:p><w:r><w:t>Paragraph {n} {}</w:t></w:r></w:p>",
                "y".repeat(800)
            )
        })
        .collect();
    let long =
        fixture::open(fixture::with_document(&fixture::body(&many), Method::Stored).as_slice())
            .unwrap();
    assert_eq!(long.pages.len(), 256);
    assert_eq!(long.notices, [Notice::Macros, Notice::Truncated]);
}
#[test]
fn docx_never_reads_objects_fields_or_external_targets() {
    // The parts never read come first, and a custom XML part (never read
    // either) last, larger than the end record's search at the file's tail.
    let mut parts = vec![
        (
            "word/vbaProject.bin",
            b"Attribute VB_Name = \"AutoOpen\"".to_vec(),
        ),
        (
            "word/embeddings/oleObject1.bin",
            b"an embedded workbook".to_vec(),
        ),
        (
            "word/afchunk.mht",
            b"MIME-Version: 1.0 an alternative chunk".to_vec(),
        ),
    ];
    parts.extend(fixture::parts(fixture::OBJECTS));
    let mut seeded = Seeded(7);
    let noise: Vec<u8> = (0..96 * 1024).map(|_| seeded.next() as u8).collect();
    parts.push(("customXml/item1.xml", noise));
    let bytes = fixture::package(&parts, Method::Deflated);
    let spy = Spy {
        bytes: bytes.clone(),
        reads: RefCell::new(Vec::new()),
    };
    let docx = fixture::open(&spy).unwrap();
    let never: Vec<(String, u64, u64)> = fixture::entry_ranges(&bytes)
        .into_iter()
        .filter(|(name, ..)| {
            matches!(
                name.as_str(),
                "word/vbaProject.bin" | "word/embeddings/oleObject1.bin" | "word/afchunk.mht"
            )
        })
        .collect();
    assert_eq!(never.len(), 3);
    for (start, end) in spy.reads.borrow().iter() {
        for (name, from, to) in &never {
            assert!(!(start < to && from < end), "read {start}..{end} of {name}");
        }
    }
    let text: String = docx.pages.iter().map(|page| page.text.as_str()).collect();
    assert!(text.contains("Before the objects.") && text.contains("After the objects."));
    assert!(text.contains("last text"));
    for absent in [
        "DDEAUTO",
        "cmd.exe",
        "INCLUDETEXT",
        "evil.example",
        "AutoOpen",
    ] {
        assert!(!text.contains(absent), "{absent}");
    }
    let blocks = all_blocks(&docx);
    let omitted: Vec<Omitted> = blocks
        .iter()
        .filter_map(|(_, block)| match block {
            TextBlock::Omitted { what } => Some(*what),
            _ => None,
        })
        .collect();
    assert_eq!(
        omitted,
        [
            Omitted::Object,
            Omitted::Object,
            Omitted::Chart,
            Omitted::Content,
            Omitted::Object
        ]
    );
    // The linked picture keeps its place and alt text, never its address.
    assert!(blocks.iter().any(|(page, block)| matches!(block,
        TextBlock::Image { image: None, alt: Some(alt), .. } if words(page, alt) == "A linked picture")));
    assert!(docx.pages.iter().all(|page| page.links.is_empty()));
    assert!(docx.notices.contains(&Notice::Macros) && docx.notices.contains(&Notice::Omitted));
}

#[test]
fn docx_extracts_the_page_text() {
    let docx = fixture::open(fixture::basic(Method::Deflated).as_slice()).unwrap();
    let (text, starts) = docx::plain(&docx);
    assert_eq!(starts.first(), Some(&(1, 0)));
    for expected in [
        "# Delivery terms",
        "  3.(b) Never open it",
        "iv. Fourth",
        "> A quoted line.",
        "```\nfn rule() -> bool {\n    true\n}\n```",
        "| Item | Qty | Note |\n| --- | --- | --- |\n| Apples | 3 | Fresh |",
        "[image: A red dot]",
        "[equation not shown]",
        "## Notes",
        "[1] Delivered by the postman, never read.",
    ] {
        assert!(text.contains(expected), "{expected:?} in {text}");
    }
    assert!(!text.contains("deleted"));
}
