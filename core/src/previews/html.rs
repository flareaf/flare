//! A bounded, single-pass reader of an HTML document's head for a
//! sender-approved preview (docs/guidelines/release.md R9;
//! docs/guidelines/envelopes.md E11). Markup is never executed, kept or
//! passed on: tags are walked once, comments and raw-text elements
//! (scripts, styles, templates) are skipped whole, and reading stops at the
//! body or the end of the head. Only a title, a description and one inline
//! JPEG metadata image are collected; publisher, site name, canonical URL
//! and every remote reference are ignored.

mod reader;

pub(crate) use reader::HeadReader;

/// The most attributes read from one tag; the rest are skipped.
const MAX_ATTRIBUTES: usize = 32;

/// What a head offers, as written (entities decoded, nothing cleaned).
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Head {
    pub title: Option<String>,
    pub og_title: Option<String>,
    pub twitter_title: Option<String>,
    pub description: Option<String>,
    pub og_description: Option<String>,
    pub twitter_description: Option<String>,
    /// The first `og:image` or `twitter:image` that is an inline
    /// `data:image/jpeg;base64,` URL: its base64 payload only.
    pub image: Option<String>,
    /// The head ended (`</head>` or `<body`) outside any comment or
    /// raw-text element: nothing after it is needed.
    pub ended: bool,
}

impl Head {
    /// The page's chosen title: its Open Graph one, then Twitter's, then
    /// the document's.
    pub fn best_title(&self) -> Option<&str> {
        self.og_title
            .as_deref()
            .or(self.twitter_title.as_deref())
            .or(self.title.as_deref())
    }

    pub fn best_description(&self) -> Option<&str> {
        self.og_description
            .as_deref()
            .or(self.twitter_description.as_deref())
            .or(self.description.as_deref())
    }
}

/// Reads `html`'s head whole. Linear in its length; never fails.
pub(crate) fn read_head(html: &str) -> Head {
    let mut reader = HeadReader::default();
    reader.feed(html.as_bytes());
    reader.finish(html.as_bytes())
}

/// The tag's attributes from `from` (just after its name), lowercase
/// names with raw values, and the position after its `>`.
fn attributes(html: &str, from: usize) -> (Vec<(String, &str)>, usize) {
    let bytes = html.as_bytes();
    let mut found = Vec::new();
    let mut at = from;
    loop {
        while at < bytes.len() && (bytes[at].is_ascii_whitespace() || bytes[at] == b'/') {
            at += 1;
        }
        if at >= bytes.len() {
            return (found, html.len());
        }
        if bytes[at] == b'>' {
            return (found, at + 1);
        }
        let name_start = at;
        while at < bytes.len()
            && !bytes[at].is_ascii_whitespace()
            && !matches!(bytes[at], b'=' | b'>' | b'/')
        {
            at += 1;
        }
        let name = html[name_start..at].to_ascii_lowercase();
        while at < bytes.len() && bytes[at].is_ascii_whitespace() {
            at += 1;
        }
        let mut value = "";
        if bytes.get(at) == Some(&b'=') {
            at += 1;
            while at < bytes.len() && bytes[at].is_ascii_whitespace() {
                at += 1;
            }
            match bytes.get(at) {
                Some(&quote @ (b'"' | b'\'')) => {
                    let begin = at + 1;
                    let end = bytes[begin..]
                        .iter()
                        .position(|b| *b == quote)
                        .map_or(bytes.len(), |end| begin + end);
                    value = &html[begin..end];
                    at = (end + 1).min(bytes.len());
                }
                Some(_) => {
                    let begin = at;
                    while at < bytes.len() && !bytes[at].is_ascii_whitespace() && bytes[at] != b'>'
                    {
                        at += 1;
                    }
                    value = &html[begin..at];
                }
                None => {}
            }
        }
        if at == name_start {
            // Nothing consumed: step over one whole character, never into one.
            at += html[at..].chars().next().map_or(1, char::len_utf8);
        } else if !name.is_empty() && found.len() < MAX_ATTRIBUTES {
            // A stray `=` and its value were stepped over, never kept.
            found.push((name, value));
        }
    }
}

fn meta(head: &mut Head, attributes: &[(String, &str)]) {
    let named = attributes
        .iter()
        .find(|(name, _)| name == "property" || name == "name")
        .map(|(_, value)| value.trim().to_ascii_lowercase());
    let Some(key) = named else {
        return;
    };
    let Some(content) = attributes
        .iter()
        .find(|(name, _)| name == "content")
        .map(|(_, value)| *value)
    else {
        return;
    };
    let slot = match key.as_str() {
        "og:title" => &mut head.og_title,
        "twitter:title" => &mut head.twitter_title,
        "description" => &mut head.description,
        "og:description" => &mut head.og_description,
        "twitter:description" => &mut head.twitter_description,
        "og:image" | "og:image:url" | "og:image:secure_url" | "twitter:image" => {
            const INLINE: &str = "data:image/jpeg;base64,";
            let trimmed = content.trim();
            if head.image.is_none()
                && trimmed
                    .get(..INLINE.len())
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(INLINE))
            {
                head.image = Some(trimmed[INLINE.len()..].to_owned());
            }
            return;
        }
        _ => return,
    };
    if slot.is_none() {
        *slot = Some(decode(content));
    }
}

/// Character references decoded: the named few a head uses and numeric
/// ones; anything else stays as written.
pub(crate) fn decode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        // At most 12 bytes are looked at for the `;`, never the rest.
        let Some(semi) = rest.as_bytes()[1..]
            .iter()
            .take(12)
            .position(|b| *b == b';')
            .map(|end| end + 1)
        else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let name = &rest[1..semi];
        let decoded = match name {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some(' '),
            _ => name
                .strip_prefix("#x")
                .or_else(|| name.strip_prefix("#X"))
                .map(|hex| u32::from_str_radix(hex, 16))
                .or_else(|| name.strip_prefix('#').map(str::parse::<u32>))
                .and_then(Result::ok)
                .and_then(char::from_u32),
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &rest[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}
