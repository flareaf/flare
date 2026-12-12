//! Format v1 and the software subset, case by case (docs/guidelines/text.md T5).

#![allow(clippy::panic)]

use super::*;

/// The visible pieces of runs: their text sliced by UTF-16 range, with
/// `*` for strong, `_` for emphasis, `` ` `` for code and `@n` for link n.
fn shown(text: &str, runs: &[TextRun]) -> Vec<String> {
    let units: Vec<u16> = text.encode_utf16().collect();
    runs.iter()
        .map(|run| {
            let mut piece = String::from_utf16_lossy(&units[run.start as usize..run.end as usize]);
            if run.strong {
                piece.push('*');
            }
            if run.emphasis {
                piece.push('_');
            }
            if run.code {
                piece.push('`');
            }
            if let Some(link) = run.link {
                piece.push_str(&format!("@{link}"));
            }
            piece
        })
        .collect()
}

fn slice(text: &str, start: u32, end: u32) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    String::from_utf16_lossy(&units[start as usize..end as usize])
}

#[test]
fn a_marker_alone_chooses_the_grammar_and_never_the_author() {
    assert_eq!(mode(Some(1), false), TextMode::V1);
    assert_eq!(mode(Some(1), true), TextMode::V1);
    // An unknown version is literal for every author, software too.
    assert_eq!(mode(Some(2), true), TextMode::Literal);
    assert_eq!(mode(Some(0), true), TextMode::Literal);
    assert_eq!(mode(None, true), TextMode::Software);
    assert_eq!(mode(None, false), TextMode::Literal);
    assert_eq!(TextFormat::known(Some(1)), Some(TextFormat::V1));
    assert_eq!(TextFormat::known(Some(9)), None);
}

#[test]
fn literal_text_has_links_and_no_blocks() {
    let text = "**not bold** https://example.org/";
    let view = project(text, TextMode::Literal);
    assert_eq!(view.mode, TextMode::Literal);
    assert!(view.blocks.is_empty());
    assert_eq!(view.links.len(), 1);
}

#[test]
fn software_text_keeps_todays_subset_and_its_payloads_literal() {
    let text = "## Plan *now*\n- one\n- two\n1. first\n12. second\n```js\nlet x = `y`\n```\n\nplain https://example.org/a";
    let view = project(text, TextMode::Software);
    assert_eq!(view.mode, TextMode::Software);
    let [heading, unordered, ordered, code, plain] = view.blocks.as_slice() else {
        panic!("unexpected blocks {:?}", view.blocks);
    };
    assert!(
        matches!(heading, TextBlock::Heading { level: 2, runs } if shown(text, runs) == ["Plan *now*"])
    );
    let TextBlock::List {
        ordered: false,
        items,
    } = unordered
    else {
        panic!("{unordered:?}");
    };
    assert_eq!(items.len(), 2);
    assert_eq!(shown(text, &items[1].runs), ["two"]);
    let TextBlock::List {
        ordered: true,
        items,
    } = ordered
    else {
        panic!("{ordered:?}");
    };
    assert_eq!(
        items.iter().map(|item| item.number).collect::<Vec<_>>(),
        [Some(1), Some(12)]
    );
    let TextBlock::Code {
        start,
        end,
        language,
    } = code
    else {
        panic!("{code:?}");
    };
    assert_eq!(slice(text, *start, *end), "let x = `y`");
    assert_eq!(language.as_deref(), Some("js"));
    // A blank line stays in the software renderer's text block.
    let TextBlock::Paragraph { runs } = plain else {
        panic!("{plain:?}");
    };
    assert_eq!(shown(text, runs), ["\nplain ", "https://example.org/a@0"]);
}

#[test]
fn v1_inline_styles_code_labels_and_escapes() {
    let text = "**bold** and *em* and `co*de*` and [the notes](https://example.org/x) \\*lit\\* snake_case_name";
    let view = project(text, TextMode::V1);
    assert_eq!(view.mode, TextMode::V1);
    let [TextBlock::Paragraph { runs }] = view.blocks.as_slice() else {
        panic!("{:?}", view.blocks);
    };
    assert_eq!(
        shown(text, runs),
        [
            "bold*",
            " and ",
            "em_",
            " and ",
            "co*de*`",
            " and ",
            "the notes@0",
            " ",
            "*lit",
            "* snake_case_name",
        ]
    );
    let [link] = view.links.as_slice() else {
        panic!("{:?}", view.links);
    };
    assert_eq!(link.destination, "https://example.org/x");
    assert!(link.label.is_some());
}

#[test]
fn nested_emphasis_and_unmatched_markers_stay_text() {
    let text = "***both*** **open *and* close** *dangling";
    let view = project(text, TextMode::V1);
    let [TextBlock::Paragraph { runs }] = view.blocks.as_slice() else {
        panic!("{:?}", view.blocks);
    };
    assert_eq!(
        shown(text, runs),
        ["both*_", " ", "open *", "and*_", " close*", " *dangling"]
    );
}

#[test]
fn only_an_exact_address_makes_a_label_a_link() {
    for text in [
        "[x](javascript:alert(1))",
        "[x](https://example.org/.)",
        "[x](https://exa\u{FFFD}mple.org/)",
        "[x](https://example.org/ more)",
        "\\[x](https://example.org/)",
        "[x]\\(https://example.org/)",
        "`[x](https://example.org/)`",
        "```\n[x](https://example.org/)\n```",
    ] {
        assert!(project(text, TextMode::V1).links.is_empty(), "{text:?}");
    }
    // Links never nest: the inner one wins, the outer stays text.
    let text = "[a [b](https://b.example/)](https://a.example/)";
    let view = project(text, TextMode::V1);
    let [link] = view.links.as_slice() else {
        panic!("{:?}", view.links);
    };
    assert_eq!(link.destination, "https://b.example/");
    // An escaped construct shows its brackets, without the backslash.
    let text = "\\[x](https://example.org/)";
    let view = project(text, TextMode::V1);
    let [TextBlock::Paragraph { runs }] = view.blocks.as_slice() else {
        panic!("{:?}", view.blocks);
    };
    assert_eq!(shown(text, runs), ["[x](https://example.org/)"]);
}

#[test]
fn v1_quotes_lists_and_paragraphs_split_on_blank_lines() {
    let text = "> one\n> *two*\n\n- a\n- b\n\n  indented\nnext";
    let view = project(text, TextMode::V1);
    let [quote, list, paragraph] = view.blocks.as_slice() else {
        panic!("{:?}", view.blocks);
    };
    let TextBlock::Quote { runs } = quote else {
        panic!("{quote:?}");
    };
    assert_eq!(shown(text, runs), ["one\n", "two_"]);
    assert!(matches!(list, TextBlock::List { ordered: false, items } if items.len() == 2));
    let TextBlock::Paragraph { runs } = paragraph else {
        panic!("{paragraph:?}");
    };
    assert_eq!(shown(text, runs), ["  indented\nnext"]);
}

#[test]
fn too_many_blocks_fall_back_to_literal() {
    let text = format!(
        "{}[site](https://example.org/a) `https://code.example/`",
        "# h\n".repeat(MAX_BLOCKS + 1)
    );
    let view = project(&text, TextMode::V1);
    assert_eq!(view.mode, TextMode::Literal);
    assert!(view.blocks.is_empty());
    // Its links stay the grammar's, as the Links page and actions read them.
    let v1: Vec<_> = scan_links(&text, Syntax::V1)
        .into_iter()
        .map(|link| (link.index, link.destination))
        .collect();
    let shown: Vec<_> = view
        .links
        .into_iter()
        .map(|link| (link.index, link.destination))
        .collect();
    assert_eq!(shown, v1);
    assert_eq!(shown, [(0, "https://example.org/a")]);
}

/// T5: an agent's unmarked text over the bound stays software with no
/// blocks, so the legacy software renderer still draws it, links and all;
/// only a chosen grammar falls back to literal.
#[test]
fn software_text_over_the_bound_stays_software() {
    let text = format!(
        "{}see https://example.org/a",
        "# h\n".repeat(MAX_BLOCKS + 1)
    );
    let view = project(&text, TextMode::Software);
    assert_eq!(view.mode, TextMode::Software);
    assert!(view.blocks.is_empty());
    assert_eq!(
        view.links
            .iter()
            .map(|link| link.destination)
            .collect::<Vec<_>>(),
        ["https://example.org/a"]
    );
    assert_eq!(project(&text, mode(Some(7), true)).mode, TextMode::Literal);
}

/// T5: a backtick pair never spans a blank line or two blocks, in the
/// projector or in the scanner the Links page reads; inside a paragraph it
/// still spans its lines.
#[test]
fn v1_code_spans_stay_inside_their_block() {
    for text in [
        "a `b\n\nc` https://example.org/",
        "- `a\n- b` https://example.org/",
        "# `h\nc` https://example.org/",
        "> `q\n> r` https://example.org/",
    ] {
        let view = project(text, TextMode::V1);
        assert_eq!(view.mode, TextMode::V1, "{text:?}");
        assert!(
            view.blocks
                .iter()
                .all(|block| !format!("{block:?}").contains("code: true")),
            "{text:?}: {:?}",
            view.blocks
        );
        let destinations: Vec<_> = view.links.iter().map(|link| link.destination).collect();
        assert_eq!(destinations, ["https://example.org/"], "{text:?}");
        assert_eq!(scan_links(text, Syntax::V1).len(), 1, "{text:?}");
    }
    let text = "a `b\nc` d";
    let view = project(text, TextMode::V1);
    let [TextBlock::Paragraph { runs }] = view.blocks.as_slice() else {
        panic!("not one paragraph");
    };
    assert_eq!(shown(text, runs), ["a ", "b\nc`", " d"]);
}

/// T5: one escape rule for labels and drawing: `\\[` is a backslash and an
/// open bracket, so the construct is a link; `\[` escapes it.
#[test]
fn backslash_parity_decides_a_labeled_link() {
    let text = "\\\\[x](https://example.org/)";
    let view = project(text, TextMode::V1);
    let [TextBlock::Paragraph { runs }] = view.blocks.as_slice() else {
        panic!("{:?}", view.blocks);
    };
    assert_eq!(shown(text, runs), ["\\", "x@0"]);
    assert_eq!(scan_links(text, Syntax::V1).len(), 1);
    for text in [
        "\\\\\\[x](https://example.org/)",
        "[x\\\\\\](https://example.org/)",
    ] {
        assert!(project(text, TextMode::V1).links.is_empty(), "{text:?}");
    }
    assert_eq!(
        project("[x\\\\](https://example.org/)", TextMode::V1)
            .links
            .len(),
        1
    );
}

/// T5: a label that draws nothing makes no link; the construct shows as
/// written, address and all, and the Links page lists nothing for it.
#[test]
fn a_blank_label_is_no_link() {
    for text in ["[](https://example.org/)", "[ \t](https://example.org/)"] {
        let view = project(text, TextMode::V1);
        assert!(view.links.is_empty(), "{text:?}");
        assert!(scan_links(text, Syntax::V1).is_empty(), "{text:?}");
        let [TextBlock::Paragraph { runs }] = view.blocks.as_slice() else {
            panic!("{:?}", view.blocks);
        };
        assert_eq!(shown(text, runs), [text]);
    }
}

/// T5: each block is given only its own code spans and links, so a long
/// list of code items costs work in proportion to its items.
#[test]
fn each_block_looks_only_at_its_own_spans() {
    let items = MAX_RUNS * 2 / 3;
    let text = "- `c`\n".repeat(items);
    inline::CONSIDERED.with(|count| count.set(0));
    let view = project(&text, TextMode::V1);
    let [TextBlock::List { items: drawn, .. }] = view.blocks.as_slice() else {
        panic!("not one list");
    };
    assert_eq!(drawn.len(), items);
    let considered = inline::CONSIDERED.with(std::cell::Cell::get);
    assert!(considered <= 4 * items, "{considered} for {items} items");
}

#[test]
fn a_draft_is_measured_cleaned_and_projected_in_its_chosen_grammar() {
    assert_eq!(draft(" \u{200B}\n\t", None), DraftText::Empty);
    let long = "x".repeat(MAX_TEXT_BYTES + 1);
    assert_eq!(
        draft(&long, Some(TextFormat::V1)),
        DraftText::TooLong {
            bytes: (MAX_TEXT_BYTES + 1) as u32
        }
    );
    let DraftText::Ok {
        text,
        bytes,
        text_mode,
        blocks,
        links,
    } = draft(
        "\n  **hi** https://example.org/\u{200B} ",
        Some(TextFormat::V1),
    )
    else {
        panic!("not projected");
    };
    assert_eq!(text, "  **hi** https://example.org/\u{FFFD} ");
    assert_eq!(bytes as usize, text.len());
    assert_eq!(text_mode, TextMode::V1);
    assert_eq!(blocks.len(), 1);
    assert!(links.is_empty());
    let DraftText::Ok {
        text_mode, blocks, ..
    } = draft("**hi**", None)
    else {
        panic!("not projected");
    };
    assert_eq!(text_mode, TextMode::Literal);
    assert!(blocks.is_empty());
}

#[test]
fn a_fence_names_its_language_lower_cased_or_none() {
    let language = |source: &str| match project(source, TextMode::V1).blocks.as_slice() {
        [TextBlock::Code { language, .. }] => language.clone(),
        other => panic!("{other:?}"),
    };
    assert_eq!(
        language("```Rust\nfn main() {}\n```").as_deref(),
        Some("rust")
    );
    assert_eq!(language("~~~c++\nint x;\n~~~").as_deref(), Some("c++"));
    assert_eq!(language("```\nplain\n```"), None);
    assert_eq!(language(&format!("```{}\nx\n```", "a".repeat(33))), None);
}
