//! The incremental tokenizer behind [`super::read_head`] (docs/guidelines/
//! release.md R9; envelopes.md E11): fed the growing body after every read,
//! it resumes where it stopped, so a response in many small pieces costs
//! one pass, and it stops only at a complete head-ending tag.

use super::{Head, attributes, decode, meta};

/// Elements whose text is never markup; skipped whole.
const RAW_TEXT: [&str; 11] = [
    "script", "style", "noscript", "template", "textarea", "xmp", "iframe", "noembed", "noframes",
    "svg", "math",
];

/// Where the tokenizer stands in the bytes read so far.
#[derive(Default)]
enum State {
    #[default]
    Text,
    /// Inside `<!-- ... -->`, searching from `search`.
    Comment {
        search: usize,
    },
    /// Inside a declaration, processing instruction or closing tag that
    /// changes nothing: up to its `>`.
    Skip {
        search: usize,
    },
    /// A tag opened at `start`, scanned up to `scan`: it is read once, when
    /// its `>` (outside a quoted value) arrives.
    Tag {
        start: usize,
        scan: usize,
        quote: Quote,
    },
    /// The text of a raw-text element from `content`, searched for its
    /// closing tag from `search`.
    Raw {
        name: &'static str,
        content: usize,
        search: usize,
    },
    Ended,
}

#[derive(Clone, Copy, Default)]
enum Quote {
    #[default]
    None,
    /// Just after `=`: a quote opens a value.
    AfterEquals,
    In(u8),
}

/// An incremental head tokenizer: fed the same growing bytes after every
/// read, it resumes where it stopped, so each byte is tokenized once and
/// each tag's metadata decoded once. It stops only at a complete `</head>`
/// or `<body ...>` tag outside any comment or raw-text element.
#[derive(Default)]
pub(crate) struct HeadReader {
    at: usize,
    state: State,
    head: Head,
}

impl HeadReader {
    /// Reads what `bytes` (everything so far) adds; `true` once the head
    /// has ended.
    pub(crate) fn feed(&mut self, bytes: &[u8]) -> bool {
        loop {
            match std::mem::take(&mut self.state) {
                State::Ended => {
                    self.state = State::Ended;
                    return true;
                }
                State::Text => {
                    let Some(open) = position(bytes, self.at, b"<") else {
                        self.at = bytes.len();
                        return false;
                    };
                    self.at = open;
                    let rest = &bytes[open..];
                    // Enough bytes to tell what the `<` opens.
                    if rest.len() < 4 && (b"<!--".starts_with(rest) || rest.len() < 2) {
                        return false;
                    }
                    self.state = match rest[1] {
                        b'!' if rest.starts_with(b"<!--") => State::Comment { search: open + 4 },
                        b'!' | b'?' => State::Skip { search: open + 2 },
                        b'/' if rest.len() < 3 => return false,
                        b'/' if rest[2].is_ascii_alphanumeric() => State::Tag {
                            start: open,
                            scan: open + 2,
                            quote: Quote::None,
                        },
                        b if b.is_ascii_alphanumeric() => State::Tag {
                            start: open,
                            scan: open + 1,
                            quote: Quote::None,
                        },
                        _ => {
                            self.at = open + 1;
                            State::Text
                        }
                    };
                }
                State::Comment { search } => match position(bytes, search, b"-->") {
                    Some(end) => self.at = end + 3,
                    None => {
                        let search = search.max(bytes.len().saturating_sub(2));
                        self.state = State::Comment { search };
                        return false;
                    }
                },
                State::Skip { search } => match position(bytes, search, b">") {
                    Some(end) => self.at = end + 1,
                    None => {
                        self.state = State::Skip {
                            search: bytes.len(),
                        };
                        return false;
                    }
                },
                State::Tag { start, scan, quote } => match tag_end(bytes, scan, quote) {
                    Ok(end) => {
                        self.at = end + 1;
                        self.state =
                            self.tag(&String::from_utf8_lossy(&bytes[start..=end]), end + 1);
                    }
                    Err(quote) => {
                        self.state = State::Tag {
                            start,
                            scan: bytes.len(),
                            quote,
                        };
                        return false;
                    }
                },
                State::Raw {
                    name,
                    content,
                    search,
                } => match raw_close(bytes, search, name) {
                    Ok(close) => {
                        if name == "title" && self.head.title.is_none() {
                            self.head.title =
                                Some(decode(&String::from_utf8_lossy(&bytes[content..close])));
                        }
                        self.state = State::Skip { search: close + 2 };
                    }
                    Err(search) => {
                        self.state = State::Raw {
                            name,
                            content,
                            search,
                        };
                        return false;
                    }
                },
            }
        }
    }

    /// The head read from all of `bytes`, the stream having ended: an
    /// unclosed title runs to the end, an unclosed tag is read as it is.
    pub(crate) fn finish(mut self, bytes: &[u8]) -> Head {
        match std::mem::take(&mut self.state) {
            State::Raw {
                name: "title",
                content,
                ..
            } if self.head.title.is_none() => {
                self.head.title = Some(decode(&String::from_utf8_lossy(&bytes[content..])));
            }
            State::Tag { start, .. } => {
                let ended = self.head.ended;
                self.tag(&String::from_utf8_lossy(&bytes[start..]), bytes.len());
                self.head.ended = ended;
            }
            State::Ended => self.head.ended = true,
            _ => {}
        }
        self.head
    }

    /// Reads one complete tag (`<` through `>`); the state after it, whose
    /// text starts at `after`.
    fn tag(&mut self, tag: &str, after: usize) -> State {
        let closing = tag.starts_with("</");
        let name_at = if closing { 2 } else { 1 };
        let name_len = tag.as_bytes()[name_at..]
            .iter()
            .take_while(|b| !name_end(**b))
            .count();
        let name = tag[name_at..name_at + name_len].to_ascii_lowercase();
        if closing && name == "head" || !closing && name == "body" {
            self.head.ended = true;
            return State::Ended;
        }
        if closing {
            return State::Text;
        }
        if name == "title" {
            return State::Raw {
                name: "title",
                content: after,
                search: after,
            };
        }
        if let Some(raw) = RAW_TEXT.iter().find(|raw| **raw == name) {
            return State::Raw {
                name: raw,
                content: after,
                search: after,
            };
        }
        if name == "meta" {
            let (attributes, _) = attributes(tag, name_at + name_len);
            meta(&mut self.head, &attributes);
        }
        State::Text
    }
}

/// The first `needle` in `bytes` at or after `from`.
fn position(bytes: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    bytes
        .get(from..)?
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|at| from + at)
}

/// The `>` ending a tag, scanning from `from` with quoted values (opened
/// just after `=`) skipped; the quote state reached when it is not there
/// yet.
fn tag_end(bytes: &[u8], from: usize, mut quote: Quote) -> Result<usize, Quote> {
    for (at, byte) in bytes.iter().enumerate().skip(from) {
        quote = match (quote, *byte) {
            (Quote::In(open), b) if b == open => Quote::None,
            (Quote::In(open), _) => Quote::In(open),
            (Quote::AfterEquals, b) if b.is_ascii_whitespace() => Quote::AfterEquals,
            (Quote::AfterEquals, b @ (b'"' | b'\'')) => Quote::In(b),
            (_, b'>') => return Ok(at),
            (_, b'=') => Quote::AfterEquals,
            _ => Quote::None,
        };
    }
    Err(quote)
}

/// The `</` of `name`'s closing tag at or after `from`, its name complete
/// (followed by a byte that cannot continue it); otherwise where to search
/// from once more bytes arrive.
fn raw_close(bytes: &[u8], from: usize, name: &str) -> Result<usize, usize> {
    let mut search = from;
    while let Some(close) = position(bytes, search, b"</") {
        let tag = close + 2;
        let Some(next) = bytes.get(tag + name.len()) else {
            return Err(close);
        };
        if bytes[tag..tag + name.len()].eq_ignore_ascii_case(name.as_bytes()) && name_end(*next) {
            return Ok(close);
        }
        search = tag;
    }
    Err(search.max(bytes.len().saturating_sub(1)))
}

/// HTML tag names end only at whitespace, `/` or `>`; punctuation such
/// as `-` belongs to the name, including in raw-text closing tags.
fn name_end(byte: u8) -> bool {
    byte.is_ascii_whitespace() || matches!(byte, b'/' | b'>')
}
