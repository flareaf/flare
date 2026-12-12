//! The one link scanner's accept and reject list (docs/guidelines/text.md T4).

use super::{MAX_LINKS, Syntax, revision, scan_links};

fn found(text: &str) -> Vec<&str> {
    scan_links(text, Syntax::Literal)
        .into_iter()
        .map(|link| link.destination)
        .collect()
}

#[test]
fn prose_punctuation_and_wrappers_stay_outside_the_link() {
    let text = concat!(
        "(https://example.org/a).,;:!?) <http://example.org/x?key=yes#top>\u{00a0}",
        "\"https://example.org/third\" «https://example.org/fourth»… ",
        "see https://example.org/last.\n",
    );
    assert_eq!(
        found(text),
        [
            "https://example.org/a",
            "http://example.org/x?key=yes#top",
            "https://example.org/third",
            "https://example.org/fourth",
            "https://example.org/last",
        ]
    );
}

#[test]
fn balanced_parentheses_belong_to_the_path() {
    assert_eq!(
        found("Read https://en.example.org/wiki/Flare_(app) (or https://example.org/(a)b)."),
        [
            "https://en.example.org/wiki/Flare_(app)",
            "https://example.org/(a)b"
        ]
    );
}

#[test]
fn multiline_prose_repeats_and_mixed_case_keep_their_spelling() {
    let text = "first\nHTTPS://Example.ORG/Path?Q=1\nagain HTTPS://Example.ORG/Path?Q=1\n";
    let links = scan_links(text, Syntax::Literal);
    assert_eq!(links.len(), 2);
    assert_eq!(links[1].index, 1);
    assert!(
        links
            .iter()
            .all(|link| link.destination == "HTTPS://Example.ORG/Path?Q=1")
    );
    assert!(links.iter().all(|link| link.host == "example.org"));
    assert_eq!(links[0].open_url(), "https://example.org/Path?Q=1");
}

#[test]
fn ranges_count_utf16_after_rtl_emoji_and_astral_text() {
    let text = "שלום 👋🏽 𝒳 مرحبا https://example.org/א then https://b.example/";
    let links = scan_links(text, Syntax::Literal);
    assert_eq!(links.len(), 2);
    let units: Vec<u16> = text.encode_utf16().collect();
    for link in &links {
        assert_eq!(&text[link.bytes.clone()], link.destination);
        let slice = &units[link.utf16.start as usize..link.utf16.end as usize];
        assert_eq!(String::from_utf16_lossy(slice), link.destination);
    }
    assert_eq!(links[0].host, "example.org");
}

#[test]
fn an_idn_shows_its_ascii_host_and_never_an_address() {
    let links = scan_links("https://bücher.example/ok", Syntax::Literal);
    assert_eq!(links[0].host, "xn--bcher-kva.example");
    assert_eq!(links[0].destination, "https://bücher.example/ok");
    assert_eq!(found("https://１２７.０.０.１/"), Vec::<&str>::new());
}

#[test]
fn unsafe_tokens_are_rejected_whole() {
    for text in [
        "https://user:pw@example.org/",
        "https://user@example.org/",
        "https://example.org\\@evil.example/",
        "\\https://example.org/",
        "https://example.org/\u{202E}gpj.exe",
        "\u{200B}https://example.org/",
        "https://exa\u{00AD}mple.org/",
        "https://example.org/\u{0007}",
        "ftp://example.org/ javascript:https://example.org/ data:text/html,x",
        "xhttps://example.org/ httpss://example.org/ https:/example.org/",
        "https:/// https:// http://?q http://#f",
        "https://a.example:80:90/ https://a.example:/ https://a.example:port/",
        "https://[::1/ https://[::1]x/ https://0x7f.1/ https://127.1/",
        "https://%65xample.org/",
        "https://example.org/<b> https://example.org/\"x https://example.org/a|b",
        "https://a.example,https://b.example/",
    ] {
        assert_eq!(found(text), Vec::<&str>::new(), "{text}");
    }
}

#[test]
fn code_is_inert_and_escapes_stay_literal() {
    let text = concat!(
        "run `curl https://a.example/` now\n",
        "``https://b.example/ `quoted` still code``\n",
        "```sh\nhttps://c.example/\n```\n",
        "\\`https://d.example/\\`\n",
        "it`s https://e.example/\n",
    );
    assert_eq!(found(text), ["https://e.example/"]);
    // A later backtick closes the open one, so the address between is code.
    assert_eq!(found("it`s https://e.example/ and `x"), Vec::<&str>::new());
    assert_eq!(found("https://f.example/`x`"), Vec::<&str>::new());
    let unclosed = "~~~\nhttps://a.example/";
    assert_eq!(found(unclosed), Vec::<&str>::new());
}

#[test]
fn software_fences_need_a_plain_info_string() {
    let text = "```not a fence!\nhttps://a.example/\n```";
    assert_eq!(
        scan_links(text, Syntax::Software)[0].destination,
        "https://a.example/"
    );
    assert!(scan_links(text, Syntax::Literal).is_empty());
    let fenced = "```rust\nhttps://a.example/\n```\nhttps://b.example/";
    for syntax in [Syntax::Literal, Syntax::Software] {
        let links = scan_links(fenced, syntax);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].destination, "https://b.example/");
    }
}

#[test]
fn twenty_links_at_most_and_bounded_text() {
    let crowded = (0..24)
        .map(|n| format!("https://example.org/{n}"))
        .collect::<Vec<_>>();
    let joined = crowded.join(" ");
    let links = scan_links(&joined, Syntax::Literal);
    assert_eq!(links.len(), MAX_LINKS);
    assert_eq!(links[19].destination, crowded[19]);
    let long = format!("https://example.org/ {}", "x".repeat(super::MAX_TEXT_BYTES));
    assert!(scan_links(&long, Syntax::Literal).is_empty());
}

#[test]
fn a_revision_names_the_exact_text_and_winning_edit() {
    let text = "a https://x.example/";
    assert_eq!(revision(text, None), revision(text, None));
    assert_ne!(revision(text, None), revision("https://x.example/ a", None));
    // A to B and back to A is a new revision: the edit that won differs.
    assert_ne!(revision(text, None), revision(text, Some("edit-2")));
    assert_eq!(revision("", None).len(), 16);
}

#[test]
fn an_empty_port_is_not_trailing_punctuation() {
    for text in [
        "https://example.test:",
        "(https://example.test:)",
        "https://example.test:.",
    ] {
        assert_eq!(found(text), Vec::<&str>::new(), "{text}");
    }
    assert_eq!(
        found("at https://example.test:8080."),
        ["https://example.test:8080"]
    );
    assert_eq!(
        found("see https://example.test/a:"),
        ["https://example.test/a"]
    );
}

#[test]
fn escaped_label_constructs_stay_inert() {
    for text in [
        "\\[label]( https://example.test/ )",
        "[label\\]( https://example.test/ )",
        "[label]\\( https://example.test/ )",
        "[label]( https://example.test/ \\)",
    ] {
        assert_eq!(found(text), Vec::<&str>::new(), "{text}");
    }
    assert_eq!(
        found("[label]( https://example.test/ ) \\[x] https://b.example/"),
        ["https://example.test/", "https://b.example/"]
    );
}

#[test]
fn software_fences_end_where_the_renderer_ends_them() {
    // The renderer's `(.*)$` refuses a line separator after the marker, so
    // this line neither closes the block nor opens one.
    let text = "```\nhttps://a.example/\n```\u{2028} \nhttps://b.example/";
    assert!(scan_links(text, Syntax::Software).is_empty());
    let closed = "```\nhttps://a.example/\n``` \nhttps://b.example/";
    assert_eq!(
        scan_links(closed, Syntax::Software)[0].destination,
        "https://b.example/"
    );
}

#[test]
fn trimming_closers_stays_linear() {
    let mut text = String::from("https://example.org/");
    while text.len() + 2 <= super::MAX_TEXT_BYTES {
        text.push_str(")]");
    }
    let started = std::time::Instant::now();
    assert_eq!(found(&text), ["https://example.org/"]);
    assert!(started.elapsed() < std::time::Duration::from_millis(250));
}

#[test]
fn an_escaped_closer_after_a_balanced_destination_stays_inert() {
    assert_eq!(
        found("[label]( https://example.test/a_(b) \\)"),
        Vec::<&str>::new()
    );
}

#[test]
fn escaped_constructs_walk_each_line_once() {
    let line = "[]".repeat(super::MAX_TEXT_BYTES / 2);
    super::code::SCANNED.with(|count| count.set(0));
    assert!(scan_links(&line, Syntax::Literal).is_empty());
    let scanned = super::code::SCANNED.with(std::cell::Cell::get);
    assert_eq!(scanned, line.len());
}

#[test]
fn brackets_nested_in_an_escaped_label_balance() {
    for text in [
        "\\[choose [one]]( https://example.test/ )",
        "[choose [one]\\]( https://example.test/ )",
        "[choose [one]]\\( https://example.test/ )",
        "[choose [one]]( https://example.test/ \\)",
        "[a [b]\\( https://example.test/ )",
        "\\[a [b [c]] d]( https://example.test/ ) ",
        "[x] \\[choose [one]]( https://example.test/ )",
    ] {
        assert_eq!(found(text), Vec::<&str>::new(), "{text}");
    }
    assert_eq!(
        found("[choose [one]]( https://example.test/ )"),
        ["https://example.test/"]
    );
    assert_eq!(
        found("\\[choose [one]]( https://a.example/ ) [b [c]]( https://b.example/ )"),
        ["https://b.example/"]
    );
}

#[test]
fn code_ranges_are_visited_once_in_source_order() {
    // Inline code, and escaped constructs with code inside: overlapping
    // ranges that merge.
    let unit = "`a` \\[`b`]( c \\) ";
    let text = unit.repeat(super::MAX_TEXT_BYTES / unit.len());
    let tokens = text.split_whitespace().count();
    let ranges = super::code::ranges(&text, Syntax::Literal).len();
    assert_eq!(ranges, 2 * (super::MAX_TEXT_BYTES / unit.len()));
    super::VISITED.with(|count| count.set(0));
    assert!(scan_links(&text, Syntax::Literal).is_empty());
    let visited = super::VISITED.with(std::cell::Cell::get);
    assert!(
        visited <= tokens + ranges,
        "{visited} > {tokens} + {ranges}"
    );
}

/// T4, T5: each labeled candidate is checked against the code ranges with
/// one cursor, so many invalid labeled candidates beside many code spans
/// cost work in proportion to them, not their product.
#[test]
fn labeled_candidates_walk_the_code_once() {
    let unit = "`c` [x](nolink) ";
    let text = unit.repeat(super::MAX_TEXT_BYTES / unit.len());
    let code = super::code::scan(&text, Syntax::V1);
    let constructs = code.constructs.len();
    assert_eq!(constructs, super::MAX_TEXT_BYTES / unit.len());
    let bound =
        text.split_whitespace().count() + code.inert().len() + constructs + code.code_only().len();
    super::VISITED.with(|count| count.set(0));
    assert!(scan_links(&text, Syntax::V1).is_empty());
    let visited = super::VISITED.with(std::cell::Cell::get);
    assert!(visited <= bound, "{visited} > {bound}");
}

/// T5: an escaped bracket inside a label is text, so the label still makes
/// a link; a construct bounded by an escaped marker stays literal.
#[test]
fn escaped_brackets_inside_a_label_are_text() {
    fn v1(text: &str) -> Vec<&str> {
        scan_links(text, Syntax::V1)
            .into_iter()
            .map(|link| link.destination)
            .collect()
    }
    for text in [
        "[a \\[ b](https://example.org/)",
        "[a \\] b](https://example.org/)",
        "[a \\[b\\] c](https://example.org/)",
    ] {
        assert_eq!(v1(text), ["https://example.org/"], "{text}");
    }
    for text in [
        "\\[a](https://example.org/)",
        "[a\\](https://example.org/)",
        "\\[a \\[ b\\](https://example.org/)",
        "[a \\[b] c](https://example.org/)",
    ] {
        assert!(v1(text).is_empty(), "{text}");
    }
}

/// T4: literal and software text keep the pairing the app's renderers had
/// before v1: a closing bracket matches the nearest opener, escaped or not,
/// and one backslash escapes, so these constructs stay inert and no address
/// inside them is salvaged as a bare link. V1 reads the same text with its
/// own escape rules.
#[test]
fn legacy_modes_keep_escaped_constructs_inert() {
    let cases = [
        "[a \\[b](https://example.org/)",
        "\\\\[x](https://example.org/)",
        "[x\\\\](https://example.org/)",
    ];
    for syntax in [Syntax::Literal, Syntax::Software] {
        for text in cases {
            assert!(scan_links(text, syntax).is_empty(), "{syntax:?}: {text}");
        }
    }
    for text in cases {
        let v1: Vec<_> = scan_links(text, Syntax::V1)
            .into_iter()
            .map(|link| (link.destination, link.label.is_some()))
            .collect();
        assert_eq!(v1, [("https://example.org/", true)], "{text}");
    }
}

#[test]
fn backtick_runs_are_scanned_linearly() {
    // Runs of every length up to 600, none ever closed: each would have
    // rescanned all that follows it.
    let block: String = (1..=600).map(|n| format!("{} x ", "`".repeat(n))).collect();
    super::SPAN_STEPS.with(|count| count.set(0));
    let mut spans = Vec::new();
    super::spans::inline_code(&block, 0..block.len(), &mut spans);
    let steps = super::SPAN_STEPS.with(std::cell::Cell::get);
    assert!(spans.is_empty());
    assert!(
        steps <= 3 * block.len(),
        "{steps} steps for {} bytes",
        block.len()
    );

    // Pairs still close at the next run of their length, escapes as before.
    let text = "a `b` ``c ` d`` \\`e `f\\` g";
    let mut spans = Vec::new();
    super::spans::inline_code(text, 0..text.len(), &mut spans);
    let drawn: Vec<&str> = spans.iter().map(|span| &text[span.clone()]).collect();
    assert_eq!(drawn, ["`b`", "``c ` d``", "`f\\`"]);
}
