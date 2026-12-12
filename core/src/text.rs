//! Text from people is cleaned and limited on the device, after decryption
//! and before sending, because the server cannot read it
//! (docs/guidelines/text.md T1–T3, T5; docs/threesix-lineage.md T-rules).
//!
//! Three rules, never mixed: a name (T1) and a token such as an address
//! keep nothing hidden; prose (T2) keeps its lines, indentation and the
//! joiners that hold one emoji or conjunct together; portable history keeps
//! the cleaner older readers check, frozen.

use unicode_segmentation::UnicodeSegmentation;

pub mod format;
pub mod links;

/// T1: a name is at most this many characters.
pub const MAX_NAME_CHARS: usize = 64;
/// T2: a text message is at most this many bytes of UTF-8.
pub const MAX_TEXT_BYTES: usize = 8192;

const JOINER: char = '\u{200D}';
/// A joiner is kept only in a cluster at most this long in UTF-8: longer
/// than any emoji sequence or conjunct, and it bounds the work per joiner.
const MAX_JOINED_BYTES: usize = 128;

/// Characters that change how surrounding text is drawn or hide text:
/// bidirectional overrides and isolates, marks and zero-width characters.
fn is_format_trick(c: char) -> bool {
    matches!(
        c,
        '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{061C}' | '\u{FEFF}'
    )
}

/// T1: control and format characters out, runs of whitespace as one space,
/// trimmed, at most 64 characters. `None` when nothing is left.
pub fn clean_name(raw: &str) -> Option<String> {
    clean_label(raw, MAX_NAME_CHARS)
}

pub(crate) fn clean_label(raw: &str, max: usize) -> Option<String> {
    let mut out = String::new();
    let mut space = false;
    let mut used = 0;
    for c in raw.chars() {
        if c.is_whitespace() {
            space = !out.is_empty();
            continue;
        }
        if c.is_control() || is_format_trick(c) {
            continue;
        }
        let added = 1 + usize::from(space);
        if used + added > max {
            break;
        }
        used += added;
        if space {
            out.push(' ');
            space = false;
        }
        out.push(c);
    }
    (!out.is_empty()).then_some(out)
}

/// T1 for a token such as an address or an id: no whitespace, no control
/// character and nothing T1 removes, a joiner included. Prose exceptions
/// never reach a token.
pub(crate) fn plain_token(raw: &str) -> bool {
    !raw.chars()
        .any(|c| c.is_whitespace() || c.is_control() || is_format_trick(c))
}

/// T2: control characters other than line feed and tab out, format tricks
/// out except a joiner that holds one grapheme together, blank lines before
/// the first words and whitespace-only lines after the last out. Indentation
/// and the spaces inside and at the ends of lines, the last line's included,
/// stay. A carriage return just before a line feed ends the line with it
/// (CRLF is one line feed); any other one is a control character. In a
/// word that holds a web address each removed character becomes a visible
/// U+FFFD instead, so removing it never makes an address that was no link
/// one (T4). Cleaning a cleaned text changes nothing.
pub fn clean_text(raw: &str) -> String {
    let mut kept = clean_lines(raw, true);
    let start = kept
        .find(|c: char| !c.is_whitespace())
        .map_or(kept.len(), |first| {
            kept[..first].rfind('\n').map_or(0, |at| at + 1)
        });
    let last = kept.trim_end().len();
    if start >= last {
        return String::new();
    }
    let end = kept[last..].find('\n').map_or(kept.len(), |at| last + at);
    kept.truncate(end);
    kept.drain(..start);
    kept
}

/// T2's rules for one piece of a larger text, neither end trimmed: a DOCX
/// page is built from such pieces (docs/guidelines/text.md T7).
pub(crate) fn clean_piece(raw: &str) -> String {
    clean_lines(raw, true)
}

/// T2 as it stood before formatted text, for portable history that older
/// readers validate: every joiner out and both ends trimmed. It
/// never changes a live message; it is applied only where a copy leaves.
pub fn clean_portable_text(raw: &str) -> String {
    clean_lines(raw, false).trim().to_owned()
}

fn clean_lines(raw: &str, joiners: bool) -> String {
    let mut kept = String::with_capacity(raw.len());
    let mut lines = raw.split('\n').peekable();
    while let Some(line) = lines.next() {
        if lines.peek().is_some() {
            clean_line(line.strip_suffix('\r').unwrap_or(line), joiners, &mut kept);
            kept.push('\n');
        } else {
            clean_line(line, joiners, &mut kept);
        }
    }
    kept
}

fn removed(c: char) -> bool {
    c != '\t' && (c.is_control() || is_format_trick(c))
}

/// T2 for one line without its line feed, word by word.
fn clean_line(line: &str, joiners: bool, kept: &mut String) {
    for word in line.split_inclusive(|c: char| c.is_whitespace() && !removed(c)) {
        if !word.chars().any(removed) {
            kept.push_str(word);
            continue;
        }
        // An address word is cleaned strictly, read from the word as
        // written: every hidden character, a joiner included, becomes a
        // visible U+FFFD, and the prose joiner exception never applies.
        if holds_address(word) {
            kept.extend(
                word.chars()
                    .map(|c| if removed(c) { '\u{FFFD}' } else { c }),
            );
            continue;
        }
        if !(joiners && word.contains(JOINER)) {
            kept.extend(word.chars().filter(|&c| !removed(c)));
            continue;
        }
        // Every other hidden character goes first; only then is each joiner
        // judged, on what is left, and again until none changes, since
        // dropping one can merge clusters. So a cleaned text cleans to
        // itself.
        let mut text: String = word
            .chars()
            .filter(|&c| c == JOINER || !removed(c))
            .collect();
        while let Some(next) = settle(&text) {
            text = next;
        }
        kept.push_str(&text);
    }
}

/// Whether `word` holds `://` once the characters T2 removes are gone.
fn holds_address(word: &str) -> bool {
    let mut seen = 0;
    for c in word.chars().filter(|&c| !removed(c)) {
        seen = match (seen, c) {
            (_, ':') => 1,
            (1, '/') => 2,
            (2, '/') => return true,
            _ => 0,
        };
    }
    false
}

/// `text` without the joiners that hold no cluster of it together; `None`
/// when every joiner holds one.
fn settle(text: &str) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    let mut changed = false;
    for cluster in text.graphemes(true) {
        for (at, c) in cluster.char_indices() {
            if c != JOINER || joins(cluster, at) {
                out.push(c);
            } else {
                changed = true;
            }
        }
    }
    changed.then_some(out)
}

/// Whether the joiner at `at` holds its cluster together: without it the
/// cluster would fall apart, as in a family emoji or a conjunct. A joiner
/// that joins nothing is hidden text and goes.
fn joins(cluster: &str, at: usize) -> bool {
    if cluster.len() > MAX_JOINED_BYTES {
        return false;
    }
    let mut without = String::with_capacity(cluster.len());
    without.push_str(&cluster[..at]);
    without.push_str(&cluster[at + JOINER.len_utf8()..]);
    without.graphemes(true).nth(1).is_some()
}

/// T2 on receipt: cleaned, then cut at the limit (see [`clip_received`]),
/// so a modified sender can neither split a cluster nor make a message
/// vanish.
pub fn clean_received_text(raw: &str) -> String {
    clip_received(clean_text(raw))
}

/// T2's cut of a cleaned text: at the limit on an extended grapheme
/// boundary, then whole clusters of whitespace trimmed off its end, since a
/// cut can land just after whitespace; a cluster that only ends in
/// whitespace, as a prepended mark and a space, stays whole. A text whose
/// first cluster alone is over the limit keeps one visible U+FFFD.
pub(crate) fn clip_received(mut text: String) -> String {
    if text.len() > MAX_TEXT_BYTES {
        let end = trim_end_clusters(&text[..grapheme_floor(&text, MAX_TEXT_BYTES)]).len();
        let cut = end < text.len() && !text[end..].starts_with(char::is_whitespace);
        text.truncate(end);
        // A cut through an address leaves a prefix that is no address the
        // sender wrote: mark it, as cleaning marks a removed character.
        let word = text.len() - text.rsplit(char::is_whitespace).next().map_or(0, str::len);
        if cut && text[word..].contains("://") {
            text.truncate(grapheme_floor(
                &text,
                MAX_TEXT_BYTES - '\u{FFFD}'.len_utf8(),
            ));
            text.push('\u{FFFD}');
        }
        if text.is_empty() {
            text.push('\u{FFFD}');
        }
    }
    text
}

/// `text` without the clusters at its end that are only whitespace.
pub(crate) fn trim_end_clusters(text: &str) -> &str {
    let end = text
        .grapheme_indices(true)
        .rev()
        .find(|(_, cluster)| !cluster.chars().all(char::is_whitespace))
        .map_or(0, |(at, cluster)| at + cluster.len());
    &text[..end]
}

/// `text` without the clusters at its start that are only whitespace.
pub(crate) fn trim_start_clusters(text: &str) -> &str {
    let start = text
        .grapheme_indices(true)
        .find(|(_, cluster)| !cluster.chars().all(char::is_whitespace))
        .map_or(text.len(), |(at, _)| at);
    &text[start..]
}

/// The end of the longest run of whole extended grapheme clusters that fits
/// in `limit` bytes. Reads no further than the limit.
fn grapheme_floor(text: &str, limit: usize) -> usize {
    let mut end = 0;
    for (at, cluster) in text.grapheme_indices(true) {
        if at + cluster.len() > limit {
            break;
        }
        end = at + cluster.len();
    }
    end
}

#[cfg(test)]
mod tests;
