//! The bounded snapshot a sender attaches to one link of a text, made from
//! the one consented page and checked again by every reader against the
//! authenticated text it arrived with (docs/guidelines/release.md R9;
//! docs/guidelines/envelopes.md E1, E11; docs/guidelines/text.md T1, T4).
//! A title and a description are cleaned like a name (T1) and cut on a
//! grapheme boundary; the host shown is always the checked link's own, and
//! an image is only a small, metadata-free JPEG that came inline in that
//! page, never a remote reference.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use unicode_segmentation::UnicodeSegmentation;

use super::jpeg::scrubbed_jpeg;
use super::{html, policy};
use crate::text::clean_label;
use crate::text::links::{Syntax, scan_links};

pub(crate) const MAX_TITLE_GRAPHEMES: usize = 160;
pub(crate) const MAX_TITLE_BYTES: usize = 640;
pub(crate) const MAX_DESCRIPTION_GRAPHEMES: usize = 320;
pub(crate) const MAX_DESCRIPTION_BYTES: usize = 1280;
/// The most a page's inline image may decode to before it is looked at.
const MAX_INLINE_BYTES: usize = 24 * 1024;
/// The most a thumbnail sent with a text may be, and its largest side. A
/// larger image would need decoding and re-encoding, which this build does
/// not do: it sends no image instead.
pub(crate) const MAX_THUMBNAIL_BYTES: usize = 8 * 1024;
pub(crate) const MAX_THUMBNAIL_SIDE: u16 = 128;
/// The most JSON one snapshot may take inside an envelope.
const MAX_WIRE_BYTES: usize = 24 * 1024;
/// The only version this build writes or reads.
const VERSION: u8 = 1;

/// The `link_preview` beside a text (E11): the link it belongs to, by its
/// exact spelling and position among the text's links, and what the page
/// said. It never replaces the link; the text stays readable without it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LinkPreview {
    pub v: u8,
    pub url: String,
    pub occurrence: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// A baseline or progressive JPEG with no metadata, base64.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
}

/// A snapshot that held against its text, with the link's own host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Checked {
    pub preview: LinkPreview,
    pub host: String,
}

impl LinkPreview {
    /// The snapshot as sent, or `None` for anything this build does not
    /// read: too large, another version, an unknown field, a wrong type.
    /// It never fails the envelope it came in.
    pub fn read(raw: &str) -> Option<LinkPreview> {
        if raw.len() > MAX_WIRE_BYTES {
            return None;
        }
        serde_json::from_str::<LinkPreview>(raw)
            .ok()
            .filter(|preview| preview.v == VERSION)
    }

    /// The snapshot as stored beside its message row.
    pub fn from_column(bytes: &[u8]) -> Option<LinkPreview> {
        std::str::from_utf8(bytes).ok().and_then(LinkPreview::read)
    }

    pub fn to_column(&self) -> Option<Vec<u8>> {
        serde_json::to_vec(self).ok()
    }

    /// This snapshot against `text`, read in `syntax`: its link must be
    /// that exact occurrence and still eligible, its words already clean
    /// and within bounds, at least one of them present. With `media` off,
    /// or an image that is not a valid thumbnail, the image is dropped and
    /// the words stay. No name is resolved and no site contacted.
    pub fn checked(mut self, text: &str, syntax: Syntax, media: bool) -> Option<Checked> {
        if self.v != VERSION {
            return None;
        }
        let links = scan_links(text, syntax);
        let link = links.iter().find(|link| link.index == self.occurrence)?;
        if link.destination != self.url {
            return None;
        }
        let target = policy::eligible(link.destination).ok()?;
        let clean_already = |value: &Option<String>, graphemes, bytes| {
            value
                .as_deref()
                .is_none_or(|value| clean(value, graphemes, bytes).as_deref() == Some(value))
        };
        if (self.title.is_none() && self.description.is_none())
            || !clean_already(&self.title, MAX_TITLE_GRAPHEMES, MAX_TITLE_BYTES)
            || !clean_already(
                &self.description,
                MAX_DESCRIPTION_GRAPHEMES,
                MAX_DESCRIPTION_BYTES,
            )
        {
            return None;
        }
        self.image = self
            .image
            .filter(|_| media)
            .filter(|image| sent_thumbnail(image));
        Some(Checked {
            preview: self,
            host: target.host,
        })
    }
}

/// The snapshot of a fetched page for the link `url` at `occurrence`, or
/// `None` when the page offers no usable title or description. Its inline
/// image is kept only with `media` on and only when already a thumbnail.
pub(crate) fn from_page(
    page: &str,
    url: &str,
    occurrence: u32,
    media: bool,
) -> Option<LinkPreview> {
    let head = html::read_head(page);
    let title = head
        .best_title()
        .and_then(|title| clean(title, MAX_TITLE_GRAPHEMES, MAX_TITLE_BYTES));
    let description = head.best_description().and_then(|description| {
        clean(
            description,
            MAX_DESCRIPTION_GRAPHEMES,
            MAX_DESCRIPTION_BYTES,
        )
    });
    if title.is_none() && description.is_none() {
        return None;
    }
    let image = if media {
        head.image.as_deref().and_then(page_thumbnail)
    } else {
        None
    };
    Some(LinkPreview {
        v: VERSION,
        url: url.to_owned(),
        occurrence,
        title,
        description,
        image,
    })
}

/// T1 for page words: control and format characters out, whitespace runs
/// as one space, then cut to `graphemes` clusters and `bytes` of UTF-8 on a
/// cluster boundary. `None` when nothing is left.
pub(crate) fn clean(raw: &str, graphemes: usize, bytes: usize) -> Option<String> {
    let cleaned = clean_label(raw, usize::MAX)?;
    let mut end = 0;
    for (count, (at, cluster)) in cleaned.grapheme_indices(true).enumerate() {
        if count >= graphemes || at + cluster.len() > bytes {
            break;
        }
        end = at + cluster.len();
    }
    let kept = cleaned[..end].trim_end();
    (!kept.is_empty()).then(|| kept.to_owned())
}

/// A page's inline JPEG as a thumbnail to send, base64, or `None`: the
/// encoded payload and the decoded bytes are bounded before anything is
/// read, and the image must already be small enough to send unchanged.
fn page_thumbnail(base64: &str) -> Option<String> {
    if base64.len() > MAX_INLINE_BYTES.div_ceil(3) * 4 {
        return None;
    }
    let bytes = STANDARD.decode(base64).ok()?;
    if bytes.len() > MAX_INLINE_BYTES {
        return None;
    }
    let scrubbed = scrubbed_jpeg(&bytes, MAX_THUMBNAIL_SIDE)?;
    (scrubbed.len() <= MAX_THUMBNAIL_BYTES).then(|| STANDARD.encode(scrubbed))
}

/// Whether a received thumbnail is one this build would have sent.
fn sent_thumbnail(base64: &str) -> bool {
    if base64.len() > MAX_THUMBNAIL_BYTES.div_ceil(3) * 4 {
        return false;
    }
    STANDARD.decode(base64).is_ok_and(|bytes| {
        bytes.len() <= MAX_THUMBNAIL_BYTES
            && scrubbed_jpeg(&bytes, MAX_THUMBNAIL_SIDE).is_some_and(|clean| clean == bytes)
    })
}

/// The checked link's syntax for a person's text with `marker`.
pub(crate) fn syntax_of(marker: Option<u8>) -> Syntax {
    crate::text::format::syntax(crate::text::format::mode(marker, false))
}
