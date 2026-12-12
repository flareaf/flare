//! T1–T5 cleaning cases (docs/guidelines/text.md).

use super::*;
use crate::outcome::DraftText;

#[test]
fn a_name_loses_tricks_and_extra_space() {
    assert_eq!(
        clean_name("  Ana\u{202E}  \tLópez\u{0007} ").as_deref(),
        Some("Ana López")
    );
    assert_eq!(clean_name(" \u{200B}\n "), None);
    assert_eq!(
        clean_name(&"x".repeat(100)).map(|n| n.chars().count()),
        Some(64)
    );
}

#[test]
fn text_keeps_lines_and_cuts_on_a_boundary() {
    assert_eq!(clean_text("  hi\u{0000}\nthere\u{2066} "), "  hi\nthere ");
    assert_eq!(
        clean_portable_text("  hi\u{0000}\nthere\u{2066} "),
        "hi\nthere"
    );
    let long = "é".repeat(MAX_TEXT_BYTES);
    let cut = clean_received_text(&long);
    assert!(cut.len() <= MAX_TEXT_BYTES && cut.len() >= MAX_TEXT_BYTES - 1);
}

#[test]
fn a_hidden_character_in_an_address_stays_visible_and_inert() {
    let cleaned =
        clean_text("go https://exa\u{200B}mple.org/ and http:\u{202E}//x.org now\u{200B}");
    assert_eq!(
        cleaned,
        "go https://exa\u{FFFD}mple.org/ and http:\u{FFFD}//x.org now"
    );
    assert!(links::scan_links(&cleaned, links::Syntax::Literal).is_empty());
    assert_eq!(
        clean_text("plain\u{200B} https://ok.example/"),
        "plain https://ok.example/"
    );
}

/// The same cases as `app/src/bridge/fixtures/cleanText.test.ts`, so
/// fixture text cleans as native text does.
const PARITY: &[(&str, &str)] = &[
    (
        "see https://example.org/\r\nnext",
        "see https://example.org/\nnext",
    ),
    ("https://example.org/\r\n", "https://example.org/"),
    ("a\r\n\r\nb\r\n", "a\n\nb"),
    (
        "go https://exa\rmple.org/ now",
        "go https://exa\u{FFFD}mple.org/ now",
    ),
    (
        "https://example.org/\r\r\nx",
        "https://example.org/\u{FFFD}\nx",
    ),
    ("https://example.org/\r", "https://example.org/\u{FFFD}"),
    ("a\rb\tc\r\n", "ab\tc"),
];

#[test]
fn crlf_ends_a_line_and_a_lone_return_still_hides() {
    for (raw, cleaned) in PARITY {
        assert_eq!(clean_text(raw), *cleaned, "{raw:?}");
    }
    let links = links::scan_links(PARITY[0].1, links::Syntax::Literal);
    assert_eq!(links[0].destination, "https://example.org/");
    assert!(links::scan_links(PARITY[3].1, links::Syntax::Literal).is_empty());
}

#[test]
fn a_cut_through_an_address_leaves_it_inert() {
    let raw = format!(
        "{} https://example.org/{}",
        "x".repeat(MAX_TEXT_BYTES - 40),
        "p".repeat(80)
    );
    let cut = clean_received_text(&raw);
    assert!(cut.len() <= MAX_TEXT_BYTES && cut.ends_with('\u{FFFD}'));
    assert!(links::scan_links(&cut, links::Syntax::Literal).is_empty());
    let whole = format!(
        "{} https://example.org/ {}",
        "x".repeat(100),
        "y".repeat(MAX_TEXT_BYTES)
    );
    assert!(!clean_received_text(&whole).contains('\u{FFFD}'));
}

#[test]
fn a_cut_after_a_multibyte_separator_does_not_panic() {
    for separator in ['\u{00A0}', '\u{3000}', '\u{2028}'] {
        for word in ["https://example.org/", "plain"] {
            let raw = format!(
                "{}{separator}{word}{}",
                "x".repeat(MAX_TEXT_BYTES - 30),
                "p".repeat(60)
            );
            let cut = clean_received_text(&raw);
            assert!(cut.len() <= MAX_TEXT_BYTES);
            assert_eq!(
                cut.ends_with('\u{FFFD}'),
                word.contains("://"),
                "{separator:?} {word}"
            );
        }
    }
}

#[test]
fn a_cut_after_a_space_is_still_clean() {
    let raw = format!("{} y", "x".repeat(MAX_TEXT_BYTES - 1));
    assert_eq!(raw.len(), MAX_TEXT_BYTES + 1);
    let cut = clean_received_text(&raw);
    assert_eq!(cut, "x".repeat(MAX_TEXT_BYTES - 1));
    assert_eq!(clean_text(&cut), cut);
}

const FAMILY: &str = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}";
const FLAG: &str = "\u{1F1EB}\u{1F1F7}";

/// T2 at 8191, 8192 and 8193 bytes with a joined family or a flag ending
/// the text: a send is measured whole and refused over the limit, and a
/// receipt keeps the cluster whole or cuts before it, never through it.
#[test]
fn the_limit_keeps_a_joined_cluster_whole_or_cuts_before_it() {
    for cluster in [FAMILY, FLAG] {
        for total in [MAX_TEXT_BYTES - 1, MAX_TEXT_BYTES, MAX_TEXT_BYTES + 1] {
            let prefix = "x".repeat(total - cluster.len());
            let raw = format!("{prefix}{cluster}");
            assert_eq!(clean_text(&raw), raw, "{total}: a holding joiner stays");
            let received = clean_received_text(&raw);
            let draft = format::draft(&raw, Some(format::TextFormat::V1));
            if total <= MAX_TEXT_BYTES {
                assert_eq!(received, raw, "{total}");
                assert!(
                    matches!(draft, DraftText::Ok { bytes, .. } if bytes as usize == total),
                    "{total}"
                );
            } else {
                assert_eq!(received, prefix, "{total}: cut before the cluster");
                assert_eq!(
                    draft,
                    DraftText::TooLong {
                        bytes: MAX_TEXT_BYTES as u32 + 1
                    }
                );
            }
        }
    }
}

/// T2: one cluster alone over the limit cannot be cut whole, so it becomes
/// one visible U+FFFD: the message neither vanishes nor splits.
#[test]
fn a_single_cluster_over_the_limit_leaves_a_visible_mark() {
    let raw = format!("e{}", "\u{0301}".repeat(MAX_TEXT_BYTES));
    assert_eq!(clean_received_text(&raw), "\u{FFFD}");
}

/// T2: a joiner stays only inside a cluster it holds together; one that
/// joins nothing is hidden text, and in an address it is marked (T4).
/// Portable copies keep the frozen cleaner, every joiner out.
#[test]
fn a_joiner_stays_only_where_it_holds_a_cluster() {
    assert_eq!(
        clean_text(&format!("hi {FAMILY}!")),
        format!("hi {FAMILY}!")
    );
    assert_eq!(clean_text("a\u{200D}b \u{200D}c\u{200D}"), "ab c");
    assert_eq!(
        clean_text("https://a\u{200D}b.org/"),
        "https://a\u{FFFD}b.org/"
    );
    assert_eq!(
        clean_portable_text(FAMILY),
        "\u{1F468}\u{1F469}\u{1F467}\u{1F466}"
    );
    assert!(!plain_token(&format!("a{FAMILY}")));
    assert_eq!(
        clean_name(&format!("Ana {FAMILY}")).as_deref(),
        Some("Ana \u{1F468}\u{1F469}\u{1F467}\u{1F466}")
    );
}

/// T2, T4: an address word keeps nothing hidden, not even a joiner that
/// holds an emoji together: each becomes a visible U+FFFD.
#[test]
fn an_address_word_marks_every_joiner() {
    let cleaned = clean_text(&format!("see https://x.org/{FAMILY} and {FAMILY}"));
    assert_eq!(
        cleaned,
        format!(
            "see https://x.org/\u{1F468}\u{FFFD}\u{1F469}\u{FFFD}\u{1F467}\u{FFFD}\u{1F466} and {FAMILY}"
        )
    );
    assert_eq!(clean_text(&cleaned), cleaned);
}

/// T2: a receipt's cut trims whole clusters of whitespace only, so a
/// prepended mark that holds a space keeps it.
#[test]
fn a_cut_trims_whole_clusters() {
    let raw = format!("{}\u{0600} y", "x".repeat(MAX_TEXT_BYTES - 3));
    assert_eq!(raw.len(), MAX_TEXT_BYTES + 1);
    let cut = clean_received_text(&raw);
    assert_eq!(cut, format!("{}\u{0600} ", "x".repeat(MAX_TEXT_BYTES - 3)));
    assert_eq!(clean_received_text(&cut), cut);
}

/// T2: blank lines before the first words and whitespace-only lines after
/// the last go; indentation, tabs, inner blank lines and the spaces ending
/// any line, the last included, stay.
#[test]
fn prose_keeps_its_indentation_and_inner_lines() {
    assert_eq!(
        clean_text("\n \n  fn main() {\n\t1\n\n  }  \n\n"),
        "  fn main() {\n\t1\n\n  }  "
    );
    assert_eq!(clean_text(" \t\n\u{200B}\n "), "");
    assert_eq!(clean_text("```\nlet a = 1;  \t"), "```\nlet a = 1;  \t");
    assert_eq!(clean_text("done  \n \t\n\u{200B}"), "done  ");
    assert_eq!(clean_portable_text("done  \n"), "done");
}

/// T2: cleaning a cleaned text changes nothing, so a sender and its reader
/// store the same source. Joiners are judged only once every other hidden
/// character is gone, and again until none changes.
#[test]
fn cleaning_is_idempotent() {
    let marks = |n: usize| "\u{0301}".repeat(n);
    // A removed control kept a joined family apart from its marks; without
    // it the family and its marks are one cluster over the joiner bound.
    let apart = format!("{FAMILY}\u{0001}{}", marks(60));
    assert_eq!(
        clean_text(&apart),
        format!("\u{1F468}\u{1F469}\u{1F467}\u{1F466}{}", marks(60))
    );
    // A prepended mark held apart only by a stray joiner joins the family
    // once that joiner goes, which takes the cluster over the bound.
    let prepended = format!("\u{0600}\u{200D}{FAMILY}{}", marks(51));
    assert!(!clean_text(&prepended).contains(JOINER));
    let near = format!("\u{0600}\u{200D}{FAMILY}{}", marks(50));
    assert!(clean_text(&near).contains(JOINER));

    const PIECES: &[&str] = &[
        "a",
        "h",
        "t",
        "p",
        ":",
        "/",
        " ",
        "\t",
        "\n",
        "\r",
        "\u{0001}",
        "\u{0085}",
        "\u{00A0}",
        "\u{2028}",
        "\u{200B}",
        "\u{200C}",
        "\u{200D}",
        "\u{202E}",
        "\u{2066}",
        "\u{FEFF}",
        "\u{0301}",
        "\u{0600}",
        "\u{1100}",
        "\u{1161}",
        "\u{0915}",
        "\u{094D}",
        "\u{1F1EB}",
        "\u{1F1F7}",
        "\u{1F468}",
        "\u{1F469}",
        "\u{FFFD}",
        FAMILY,
        "\u{0301}\u{0301}\u{0301}\u{0301}\u{0301}\u{0301}\u{0301}\u{0301}\u{0301}\u{0301}",
    ];
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = |bound: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        usize::try_from(state % bound as u64).unwrap_or(0)
    };
    let mut cases = vec![apart, prepended, near];
    for _ in 0..4000 {
        let len = next(48);
        cases.push((0..len).map(|_| PIECES[next(PIECES.len())]).collect());
    }
    for raw in &cases {
        let once = clean_text(raw);
        assert_eq!(clean_text(&once), once, "{raw:?}");
        let portable = clean_portable_text(raw);
        assert_eq!(clean_portable_text(&portable), portable, "{raw:?}");
        let received = clean_received_text(raw);
        assert_eq!(clean_received_text(&received), received, "{raw:?}");
    }
}
