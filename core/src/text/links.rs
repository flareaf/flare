//! Absolute web addresses in message text, found one way for the timeline,
//! the local Links page and the native open and copy actions
//! (docs/guidelines/text.md T3, T4; docs/guidelines/app.md F2, F3).
//!
//! A link is the exact visible spelling of an `http` or `https` address
//! that stands alone between whitespace and prose punctuation. A token that
//! hides anything, names credentials, spells its host two ways or touches
//! code is no link at all: its safe-looking prefix is never salvaged.

use reqwest::Url;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::MAX_TEXT_BYTES;

/// At most this many links in one message, in the timeline, on the Links
/// page and for an action alike.
pub const MAX_LINKS: usize = 20;

/// How the sender's text is shown, which decides what is code and whether
/// a `[label](address)` construct is a link (docs/guidelines/text.md T5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Syntax {
    /// A person's text, shown literally. Any fence-looking line starts code.
    Literal,
    /// Software (agent) text, shown by the app's block renderer: a fence
    /// opens only with an info string of word characters, `.`, `+` or `-`.
    Software,
    /// Text its sender marked as format v1: fences open as in software
    /// text, and an unescaped `[label](address)` outside code whose whole
    /// address is a link shows its label.
    V1,
}

/// One accepted link in a source text, in text order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Occurrence<'a> {
    /// Its position among the links of this text, from 0.
    pub index: u32,
    /// The exact original spelling, used for inspection and Copy.
    pub destination: &'a str,
    /// UTF-8 byte range of `destination` in the source.
    pub bytes: std::ops::Range<usize>,
    /// UTF-16 half-open range of `destination`, as the webview counts.
    pub utf16: std::ops::Range<u32>,
    /// The host as it resolves, ASCII (an IDN in its `xn--` form).
    pub host: String,
    url: Url,
    /// UTF-8 byte range of the label shown in its place, for a labeled
    /// link of v1 text; `None` for an address shown as written.
    pub label: Option<std::ops::Range<usize>>,
}

impl Occurrence<'_> {
    /// The parsed address to hand the system browser, only after the exact
    /// destination was matched.
    pub fn open_url(&self) -> &str {
        self.url.as_str()
    }
}

/// The checked handle of one link: the webview passes it back unchanged and
/// core reopens the message to authorize it (app.md F2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkTarget {
    pub chat_id: String,
    pub message_id: String,
    /// Names the exact text the link was read from; any change voids it.
    pub revision: String,
    /// The link's position among the message's links, from 0.
    pub occurrence: u32,
    /// The exact original spelling shown in the sheet.
    pub destination: String,
    /// For a link on a document's page: which attachment and page. Its
    /// `revision` then names that page as core projected it (text.md T6).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document: Option<DocumentLocus>,
}

/// Where in a message's document a link stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentLocus {
    pub index: u32,
    pub page: u32,
    /// On a PDF page: the link annotation's place in the page's `/Annots`,
    /// which must still be a `/URI` link to this destination (T6).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotation: Option<u32>,
}

/// A link run in a message's text, in UTF-16 code units.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TextLink {
    pub start: u32,
    pub end: u32,
    pub host: String,
    pub target: LinkTarget,
    /// On a PDF page: the annotation the link is drawn over.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub area: Option<crate::document::LinkArea>,
}

/// The revision of a message's text: a short digest of the winning edit's
/// identity and the exact bytes, so text edited back to an earlier spelling
/// is still a new revision. `edit` is `None` for text never edited.
pub fn revision(source: &str, edit: Option<&str>) -> String {
    let mut hash = Sha256::new();
    hash.update(edit.unwrap_or("").as_bytes());
    hash.update([0]);
    hash.update(source.as_bytes());
    let digest = hash.finalize();
    digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Every link of `source`, in order, at most [`MAX_LINKS`]. Text longer
/// than a message may be has none.
pub fn scan_links(source: &str, syntax: Syntax) -> Vec<Occurrence<'_>> {
    if source.len() > MAX_TEXT_BYTES {
        return Vec::new();
    }
    scan_with(source, &code::scan(source, syntax))
}

/// [`scan_links`] over code already found in `source`, so the formatter
/// reads one scan. A labeled link's address must be a link as a whole: a
/// prefix of it is never salvaged.
pub(super) fn scan_with<'a>(source: &'a str, code: &code::Code) -> Vec<Occurrence<'a>> {
    let mut found = Vec::new();
    if source.len() > MAX_TEXT_BYTES {
        return found;
    }
    let inert = code.inert();
    // Constructs and code ranges both run in source order: one cursor walks
    // the code once for all of them.
    let code_only = code.code_only();
    let mut next_span = 0;
    let mut labeled = code
        .constructs
        .iter()
        .filter(|construct| {
            if construct.destination.is_none() {
                return false;
            }
            while code_only.get(next_span).is_some_and(|range| {
                note_visit();
                range.end <= construct.whole.start
            }) {
                next_span += 1;
            }
            code_only
                .get(next_span)
                .is_none_or(|range| range.start >= construct.whole.end)
        })
        .peekable();
    // Tokens, labels and code ranges all run in source order: one cursor serves.
    let mut next_code = 0;
    let mut utf16 = 0u32;
    let mut token: Option<(usize, u32)> = None;
    let mut chars = source.char_indices().peekable();
    while let Some((at, ch)) = chars.next() {
        while let Some(construct) = labeled.next_if(|construct| {
            construct
                .destination
                .as_ref()
                .is_some_and(|address| address.start <= at)
        }) {
            let Some(address) = construct
                .destination
                .clone()
                .filter(|address| !source[address.clone()].contains(char::is_whitespace))
            else {
                continue;
            };
            if let Some(link) = accept(source, address.clone(), utf16, found.len())
                .filter(|link| link.bytes == address)
            {
                found.push(Occurrence {
                    label: Some(construct.label.clone()),
                    ..link
                });
                if found.len() == MAX_LINKS {
                    return found;
                }
            }
        }
        let space = ch.is_whitespace();
        if !space && token.is_none() {
            token = Some((at, utf16));
        }
        utf16 += ch.len_utf16() as u32;
        let last = chars.peek().is_none();
        if let Some((start, start16)) = token
            && (space || last)
        {
            let end = if space { at } else { source.len() };
            token = None;
            while inert.get(next_code).is_some_and(|range| range.end <= start) {
                note_visit();
                next_code += 1;
            }
            note_visit();
            if inert.get(next_code).is_some_and(|range| range.start < end) {
                continue;
            }
            if let Some(link) = accept(source, start..end, start16, found.len()) {
                found.push(link);
                if found.len() == MAX_LINKS {
                    break;
                }
            }
        }
    }
    found
}

#[cfg(test)]
thread_local! {
    /// Code ranges `scan_links` examined, for the linear-work test.
    static VISITED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn note_visit() {
    #[cfg(test)]
    VISITED.with(|count| count.set(count.get() + 1));
}

const OPENERS: &[char] = &[
    '(', '[', '{', '<', '"', '\'', '“', '‘', '«', '‹', '（', '「', '『', '【', '《', '〈',
];
const CLOSERS: &[char] = &[
    '.', ',', ';', ':', '!', '?', '>', '"', '\'', '”', '’', '»', '›', '…', '。', '、', '，', '！',
    '？', '：', '；', '）', '」', '』', '】', '》', '〉',
];

fn accept(
    source: &str,
    token: std::ops::Range<usize>,
    utf16: u32,
    index: usize,
) -> Option<Occurrence<'_>> {
    let text = &source[token.clone()];
    // U+FFFD stands where T2 removed a hidden character from an address.
    if text.chars().any(hides) || text.contains(['\\', '\u{FFFD}']) {
        return None;
    }
    let lead = text.len() - text.trim_start_matches(OPENERS).len();
    let mut link = &text[lead..];
    let rest = strip_scheme(link)?;
    // Delimiters are counted once and updated as the end is trimmed.
    let mut count = [0usize; 6];
    for ch in link.chars() {
        if let Some(at) = "()[]{}".find(ch) {
            count[at] += 1;
        }
    }
    loop {
        let last = link.chars().next_back()?;
        let closer = match last {
            ')' => Some(1),
            ']' => Some(3),
            '}' => Some(5),
            _ => None,
        };
        let unbalanced = closer.is_some_and(|at| count[at - 1] < count[at]);
        if !(CLOSERS.contains(&last) || unbalanced) {
            break;
        }
        if let Some(at) = closer {
            count[at] -= 1;
        }
        link = &link[..link.len() - last.len_utf8()];
    }
    let trimmed = rest.len() - (text.len() - lead - link.len());
    // A port delimiter is the authority's, never trailing prose punctuation.
    let authority = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    if trimmed < authority && rest[trimmed..authority].contains(':') {
        return None;
    }
    let rest = &rest[..trimmed];
    if link
        .chars()
        .any(|ch| matches!(ch, '"' | '<' | '>' | '^' | '`' | '{' | '}' | '|'))
    {
        return None;
    }
    let (url, host) = checked(link, rest)?;
    let start = token.start + lead;
    let start16 = utf16 + text[..lead].encode_utf16().count() as u32;
    Some(Occurrence {
        index: u32::try_from(index).ok()?,
        destination: link,
        bytes: start..start + link.len(),
        utf16: start16..start16 + link.encode_utf16().count() as u32,
        host,
        url,
        label: None,
    })
}

/// What follows `http://` or `https://`, matched without regard to case.
fn strip_scheme(link: &str) -> Option<&str> {
    ["https://", "http://"].iter().find_map(|scheme| {
        let head = link.get(..scheme.len())?;
        head.eq_ignore_ascii_case(scheme)
            .then(|| &link[scheme.len()..])
    })
}

/// The parsed address and its ASCII host, when the visible authority names
/// exactly one host the way the parser reads it.
fn checked(link: &str, rest: &str) -> Option<(Url, String)> {
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() || authority.contains(['@', '%']) {
        return None;
    }
    let (host, port) = match authority.strip_prefix('[') {
        Some(inside) => {
            let (address, after) = inside.split_once(']')?;
            (&authority[..address.len() + 2], after)
        }
        None => match authority.split_once(':') {
            Some((host, _)) => (host, &authority[host.len()..]),
            None => (authority, ""),
        },
    };
    if let Some(digits) = port.strip_prefix(':') {
        if digits.is_empty() || digits.len() > 5 || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    } else if !port.is_empty() {
        return None;
    }
    if host.is_empty() {
        return None;
    }
    let url = Url::parse(link).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let parsed = url.host_str()?.to_owned();
    // A non-ASCII spelling may name only a domain, never map onto an address.
    let same = if host.is_ascii() {
        parsed == host.to_ascii_lowercase()
    } else {
        parsed.is_ascii()
            && !parsed.starts_with('[')
            && parsed.parse::<std::net::Ipv4Addr>().is_err()
    };
    same.then_some((url, parsed))
}

/// Control characters and characters that hide or reorder text.
pub(crate) fn hides(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{00AD}'
                | '\u{034F}'
                | '\u{061C}'
                | '\u{115F}'
                | '\u{1160}'
                | '\u{17B4}'
                | '\u{17B5}'
                | '\u{180B}'..='\u{180F}'
                | '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{206F}'
                | '\u{3164}'
                | '\u{FE00}'..='\u{FE0F}'
                | '\u{FEFF}'
                | '\u{FFA0}'
                | '\u{FFF0}'..='\u{FFFB}'
                | '\u{1BCA0}'..='\u{1BCA3}'
                | '\u{1D173}'..='\u{1D17A}'
                | '\u{E0000}'..='\u{E0FFF}'
        )
}

pub(super) mod code;
mod spans;
mod web;
pub(crate) use code::{FenceLines, fence_lines, uncuttable};
#[cfg(test)]
pub(crate) use spans::SPAN_STEPS;
pub(crate) use web::web_address;

#[cfg(test)]
mod tests;
