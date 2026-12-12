//! The BIP-39 English word list, embedded once, for the link code's check
//! words (`pake.rs`; roadmap decision 28; docs/guidelines/agents.md A5).

use std::sync::LazyLock;

/// The 2048 words in file order.
pub static WORDS: LazyLock<Vec<&'static str>> =
    LazyLock::new(|| include_str!("words.txt").lines().collect());

pub fn word(index: u16) -> Option<&'static str> {
    WORDS.get(usize::from(index)).copied()
}

#[cfg(test)]
mod tests {
    use super::{WORDS, word};
    use crate::codec::sha256;

    #[test]
    fn the_list_is_bip39_english() {
        assert_eq!(WORDS.len(), 2048);
        assert_eq!(
            sha256(include_bytes!("words.txt")),
            [
                0x2f, 0x5e, 0xed, 0x53, 0xa4, 0x72, 0x7b, 0x4b, 0xf8, 0x88, 0x0d, 0x8f, 0x3f, 0x19,
                0x9e, 0xfc, 0x90, 0xe5, 0x85, 0x03, 0x64, 0x6d, 0x9f, 0xf8, 0xef, 0xf3, 0xa2, 0xed,
                0x3b, 0x24, 0xdb, 0xda,
            ]
        );
        assert_eq!(word(0), Some("abandon"));
        assert_eq!(word(2047), Some("zoo"));
        assert_eq!(word(2048), None);
    }
}
