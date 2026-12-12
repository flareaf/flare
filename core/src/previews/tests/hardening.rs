//! Hostile pages and addresses: malformed markup never panics, a head end
//! inside a comment or script never counts, encoded letters and dot
//! segments never pass the path policy, and an incomplete JPEG never
//! becomes a thumbnail (docs/guidelines/release.md R9; envelopes.md E11).

use super::super::html::read_head;
use super::super::jpeg::{prefix_code, scrubbed_jpeg};
use super::super::policy::eligible;
use super::jpeg;

/// A deterministic byte stream (xorshift), no randomness between runs.
fn bytes(mut seed: u64, len: usize) -> Vec<u8> {
    (0..len)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as u8
        })
        .collect()
}

#[test]
fn malformed_markup_never_panics() {
    let pieces: [&[u8]; 12] = [
        b"<meta ",
        b"=\"",
        b"\xc3\xa9",
        b"\xe2\x82\xac",
        b"'",
        b"\"",
        b"=",
        b">",
        b"<title>",
        b"</",
        b"<!--",
        b"\xf0\x9f\x98\x80",
    ];
    for seed in 1..=2000u64 {
        let noise = bytes(seed, 64);
        let mut page = b"<head>".to_vec();
        for byte in &noise {
            page.extend_from_slice(pieces[usize::from(*byte) % pieces.len()]);
        }
        let head = read_head(&String::from_utf8_lossy(&page));
        assert!(
            head.title
                .as_deref()
                .is_none_or(|title| title.len() <= page.len())
        );
    }
    // The reviewed case: an empty-named attribute with a quoted value just
    // before a multibyte character.
    let head = read_head("<head><meta =\"x\"é content=\"a\" name=description></head>");
    assert_eq!(head.description.as_deref(), Some("a"));
}

#[test]
fn a_head_end_inside_a_comment_or_script_does_not_count() {
    assert!(!read_head("<head><!-- </head> --><title>T</title>").ended);
    assert!(!read_head("<head><script>'</head>'</script><title>T</title>").ended);
    let whole = read_head("<head><!-- </head> --><title>T</title></head><body>");
    assert!(whole.ended);
    assert_eq!(whole.title.as_deref(), Some("T"));
}

#[test]
fn encoded_letters_and_dot_segments_are_refused() {
    for refused in [
        "https://news.flare-fixture.net/r%65set-password",
        "https://news.flare-fixture.net/%69/abc",
        "https://news.flare-fixture.net/a/%2E%2E/b",
        "https://news.flare-fixture.net/a/./b",
        "https://news.flare-fixture.net/a/../b",
        "https://news.flare-fixture.net/t%6Fken",
        "https://news.flare-fixture.net/caf\u{e9}",
    ] {
        assert!(eligible(refused).is_err(), "{refused}");
    }
    assert!(eligible("https://news.flare-fixture.net/caf%C3%A9").is_ok());
}

#[test]
fn incomplete_jpegs_are_refused() {
    let whole = jpeg(16, &[]);
    assert!(scrubbed_jpeg(&whole, 128).is_some());
    // No entropy-coded data between the scan header and the end.
    let scan_end = whole.len() - 2 - 5;
    let mut empty_scan = whole[..scan_end].to_vec();
    empty_scan.extend([0xff, 0xd9]);
    assert_eq!(scrubbed_jpeg(&empty_scan, 128), None);
    // A Huffman table whose counts promise more symbols than it holds.
    let mut short_table = whole.clone();
    let dht = short_table
        .windows(2)
        .position(|pair| pair == [0xff, 0xc4])
        .expect("a table");
    short_table[dht + 5] = 2;
    assert_eq!(scrubbed_jpeg(&short_table, 128), None);
    // A quantization table cut short.
    let mut short_quant = whole;
    let dqt = short_quant
        .windows(2)
        .position(|pair| pair == [0xff, 0xdb])
        .expect("a table");
    short_quant[dqt + 3] = 0x40;
    assert_eq!(scrubbed_jpeg(&short_quant, 128), None);
}

#[test]
fn credential_delimiters_and_decoded_controls_are_refused() {
    for refused in [
        "https://news.flare-fixture.net/a/token=abc",
        "https://news.flare-fixture.net/key=x/today",
        "https://news.flare-fixture.net/user:pw/today",
        "https://news.flare-fixture.net/a%E2%80%AEb",
        "https://news.flare-fixture.net/a%C2%ADb",
        "https://news.flare-fixture.net/a%E2%81%A0b",
        "https://news.flare-fixture.net/a%C2%85b",
        "https://news.flare-fixture.net/a%FFb",
        "https://news.flare-fixture.net/a%F3%A0%80%81b",
    ] {
        assert!(eligible(refused).is_err(), "{refused}");
    }
    assert!(eligible("https://news.flare-fixture.net/a/today").is_ok());
}

#[test]
fn a_huffman_table_must_fit_a_prefix_code() {
    let counts = |head: &[u8]| {
        let mut all = [0u8; 16];
        all[..head.len()].copy_from_slice(head);
        all
    };
    assert!(prefix_code(&counts(&[1])));
    assert!(prefix_code(&counts(&[1, 1, 1])));
    assert!(prefix_code(&counts(&[0, 3])));
    // Every code of a length used, the all-ones one included: refused.
    assert!(!prefix_code(&counts(&[2])));
    assert!(!prefix_code(&counts(&[0, 4])));
    // More codes than the shorter ones leave room for.
    assert!(!prefix_code(&counts(&[1, 3])));
    assert!(!prefix_code(&[255; 16]));
}

#[test]
fn decoded_paths_obey_the_link_scanners_hidden_character_rules() {
    for segment in ["a%E2%81%AAz", "a%CD%8Fz", "a%E1%85%9Fz", "a%EF%B8%8Fz"] {
        assert!(eligible(&format!("https://news.flare-fixture.net/{segment}")).is_err());
    }
}

#[test]
fn restart_markers_are_not_entropy_but_a_stuffed_byte_is() {
    let whole = jpeg(16, &[]);
    let mut prefix = whole[..whole.len() - 7].to_vec();
    prefix.extend([0xff, 0xd0, 0xff, 0xd1, 0xff, 0xd9]);
    assert_eq!(scrubbed_jpeg(&prefix, 128), None);
    prefix.truncate(prefix.len() - 2);
    prefix.extend([0xff, 0x00, 0xff, 0xd9]);
    assert!(scrubbed_jpeg(&prefix, 128).is_some());
}
