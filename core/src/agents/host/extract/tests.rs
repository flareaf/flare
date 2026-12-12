//! Text an agent reads: cleaned as prose, never cut at a message's limit,
//! capped on a grapheme, markdown returned as bounded source
//! (docs/guidelines/agents.md A12; docs/guidelines/text.md T2).

#![allow(clippy::unwrap_used, clippy::panic)]

use super::super::text::{HostTextState, HostUnreadable, HostWindowError};
use super::{MAX_EXTRACT_BYTES, capped, text_of};

fn whole(bytes: &[u8]) -> String {
    let text = text_of(bytes, true);
    assert_eq!(text.state, HostTextState::Text);
    assert!(!text.truncated);
    text.window(0, usize::MAX).unwrap().text.to_owned()
}

#[test]
fn cleaned_document_text_is_not_clipped_at_8192() {
    let mut raw = String::from("\u{FEFF}# Title\u{202E}\u{0007}\r\n");
    for line in 0..2_000 {
        raw.push_str(&format!("Line {line}\u{200B} of the spec.\n"));
    }
    let text = whole(raw.as_bytes());
    assert!(text.len() > 3 * crate::text::MAX_TEXT_BYTES);
    assert!(text.starts_with("# Title\nLine 0 of the spec.\n"));
    assert!(text.ends_with("Line 1999 of the spec."));
    assert!(!text.contains(['\u{202E}', '\u{0007}', '\u{200B}', '\r', '\u{FEFF}']));
    assert_eq!(text, crate::text::clean_text(&text));
}

#[test]
fn extract_cap_cuts_on_a_grapheme() {
    // A family emoji is one cluster of 25 bytes: the cap falls inside one.
    let family = "👨\u{200D}👩\u{200D}👧\u{200D}👦";
    let mut source = "x".repeat(MAX_EXTRACT_BYTES - 10);
    source.push_str(family);
    source.push_str(family);
    let (cut, truncated) = capped(source);
    assert!(truncated);
    assert_eq!(cut.len(), MAX_EXTRACT_BYTES - 10);
    let (kept, truncated) = capped("y".repeat(MAX_EXTRACT_BYTES));
    assert!(!truncated && kept.len() == MAX_EXTRACT_BYTES);
    // Unknown EOF also drops the final complete-looking cluster: its
    // combining suffix might start beyond the prefix.
    let mut partial = "é".repeat(4).into_bytes();
    partial.pop();
    let text = text_of(&partial, false);
    assert!(text.truncated);
    assert_eq!(text.window(0, 64).unwrap().text, "éé");
    let broken = text_of(b"ok \xff\xfe then", true);
    assert_eq!(
        broken.state,
        HostTextState::Unreadable(HostUnreadable::NotUtf8)
    );
}

#[test]
fn markdown_bomb_is_returned_as_bounded_source() {
    let mut bomb = ">".repeat(2_000);
    bomb.push_str(" deep\n\n");
    for row in 0..500 {
        bomb.push('|');
        for column in 0..50 {
            bomb.push_str(&format!(" r{row}c{column} |"));
        }
        bomb.push('\n');
    }
    let text = whole(bomb.as_bytes());
    assert_eq!(text, bomb.trim_end());
    let read = text_of(bomb.as_bytes(), true);
    let first = read.window(0, 4096).unwrap();
    assert!(first.text.len() <= 4096 && first.text.starts_with(">>>>"));
    let next = first.next_offset.unwrap();
    let second = read.window(next, 4096).unwrap();
    assert_eq!(second.offset, next);
    assert!(
        read.window(next + 1, 4096).is_ok(),
        "ASCII is all grapheme boundaries"
    );
    let emoji = text_of("a👍🏽b".as_bytes(), true);
    assert_eq!(
        emoji.window(2, 64).err(),
        Some(HostWindowError::Offset),
        "inside a character"
    );
    assert_eq!(emoji.window(5, 64).err(), Some(HostWindowError::Offset));
    assert_eq!(emoji.window(1, 64).unwrap().text, "👍🏽b");
}

#[test]
fn a_window_never_splits_or_outgrows_a_cluster() {
    // One cluster of 1 + 2 × 3000 bytes: a base and its combining marks.
    let mut text = String::from("x a");
    text.push_str(&"\u{0301}".repeat(3_000));
    text.push_str(" y");
    let read = text_of(text.as_bytes(), true);
    let first = read.window(0, 4096).unwrap();
    assert_eq!(first.text, "x ");
    let at = first.next_offset.unwrap();
    assert_eq!(
        read.window(at, 4096).err(),
        Some(HostWindowError::TooLarge { needed: 6_001 })
    );
    let whole = read.window(at, 8192).unwrap();
    assert_eq!(whole.text.len(), 6_003);
    assert!(whole.text.ends_with(" y") && whole.next_offset.is_none());
}

#[test]
fn incomplete_empty_pdf_is_never_reported_as_a_scan() {
    use crate::document::pdf::{PdfInfo, PdfText};
    for truncated in [false, true] {
        let read = PdfText {
            pages: vec!["\u{200B}\n".into()],
            truncated,
            info: PdfInfo {
                title: Some("Untitled scan".into()),
                ..PdfInfo::default()
            },
            ..PdfText::default()
        };
        let text = super::pdf_text(read);
        let reason = if truncated {
            HostUnreadable::Incomplete
        } else {
            HostUnreadable::NoTextLayer
        };
        assert_eq!(text.state, HostTextState::Unreadable(reason));
        assert_eq!(text.truncated, truncated);
        assert_eq!(
            text.metadata.unwrap().title.as_deref(),
            Some("Untitled scan")
        );
    }
    let text = super::pdf_text(PdfText {
        pages: vec!["Known text before the damage".into()],
        truncated: true,
        ..PdfText::default()
    });
    assert_eq!(text.state, HostTextState::Text);
    assert!(text.truncated);
    assert_eq!(
        text.window(0, 4096).unwrap().text,
        "Known text before the damage"
    );
}

#[test]
fn unknown_eof_drops_the_possibly_split_final_grapheme() {
    // Scaled-down raw-prefix case: controls clean away, so the output cap
    // does not run. The raw limit can fall before or inside a combining
    // suffix. Neither apparent final cluster may be exposed.
    for suffix in ["a", "a\u{0301}", "👨\u{200D}👩"] {
        let raw = format!("\0\0\0known {suffix}");
        let partial = text_of(raw.as_bytes(), false);
        assert_eq!(partial.window(0, 4096).unwrap().text, "known ");
        assert!(partial.truncated);
        let complete = text_of(raw.as_bytes(), true);
        assert_eq!(
            complete.window(0, 4096).unwrap().text,
            format!("known {suffix}")
        );
    }
    // When the output cap cut earlier, its last complete cluster stays.
    let capped = text_of("x".repeat(MAX_EXTRACT_BYTES + 10).as_bytes(), false);
    assert_eq!(capped.total_bytes(), MAX_EXTRACT_BYTES);
    assert!(capped.truncated);
}
