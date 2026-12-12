//! Encrypted blob pointers and optional display metadata (ARCHITECTURE.md
//! D10; docs/guidelines/envelopes.md E1, E3, E10; delivery.md D11–D12;
//! text.md T2, T6).

use std::fmt;

use serde::de::value::MapDeserializer;
use serde::de::{self, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Media {
    pub attachments: Vec<Attachment>,
    pub caption: Option<String>,
    pub reply_to: Option<String>,
    #[serde(default)]
    pub forwarded: bool,
    /// Members named in the excerpt of a long form, as `Body::Text` names
    /// them (E10); omitted when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Attachment {
    pub blob_id: String,
    pub key: String,
    pub digest: String,
    pub size: u64,
    pub media_type: String,
    pub name: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration_ms: Option<u32>,
    pub waveform: Option<String>,
    pub thumbnail: Option<String>,
    /// The author's optional description of an image. Older readers ignore
    /// it; a value that is not text is dropped here, never the attachment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alt: Option<String>,
    /// What a document attachment is to its readers (E10). Read
    /// tolerantly: anything malformed, repeated or unknown is no meta,
    /// never a lost message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub document: Option<DocumentMeta>,
    /// SHA-256 commitments to each group of 16 sealed records, base64url
    /// without padding, for verified-prefix playback (E12). Older readers
    /// ignore it; anything but one string is no commitment, never a lost
    /// file. Receiving checks it against the pointer's own length.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progressive_v1: Option<String>,
}

/// A document pointer's meta. `long_form` claims that the message's v1
/// caption is the opening of this `text/markdown` file; `pages` and
/// `cover` describe a PDF before it is downloaded (E10). Values here have
/// the right type only: receiving checks their range and the file's type.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct DocumentMeta {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub long_form: bool,
    /// A PDF's page count, as its sender's core counted it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pages: Option<u64>,
    /// A PDF's first page, a small base64url JPEG.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cover: Option<String>,
}

impl DocumentMeta {
    fn is_empty(&self) -> bool {
        !self.long_form && self.pages.is_none() && self.cover.is_none()
    }
}

/// Every field but `document`, read strictly as before: a repeated key is
/// refused, an unknown one ignored.
#[derive(Deserialize)]
struct Fields {
    blob_id: String,
    key: String,
    digest: String,
    size: u64,
    media_type: String,
    name: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    duration_ms: Option<u32>,
    waveform: Option<String>,
    thumbnail: Option<String>,
    #[serde(default, deserialize_with = "optional_text")]
    alt: Option<String>,
}

impl<'de> Deserialize<'de> for Attachment {
    fn deserialize<D: Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
        decoder.deserialize_map(Pointer)
    }
}

struct Pointer;

impl<'de> Visitor<'de> for Pointer {
    type Value = Attachment;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an attachment")
    }

    /// `document` and `progressive_v1` are read on their own, a repeated
    /// one being no meta; every other key goes, as sent and in order, to
    /// the strict reader.
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Attachment, A::Error> {
        let mut document: Option<Option<DocumentMeta>> = None;
        let mut progressive: Option<Option<String>> = None;
        let mut rest = Vec::new();
        while let Some(key) = map.next_key::<String>()? {
            if key == "document" {
                let Meta(meta) = map.next_value()?;
                document = Some(document.map_or(meta, |_| None));
            } else if key == "progressive_v1" {
                let value = map.next_value::<serde_json::Value>()?;
                let text = value.as_str().map(str::to_owned);
                progressive = Some(progressive.map_or(text, |_| None));
            } else {
                rest.push((key, map.next_value::<serde_json::Value>()?));
            }
        }
        let fields = Fields::deserialize(MapDeserializer::<_, serde_json::Error>::new(
            rest.into_iter(),
        ))
        .map_err(de::Error::custom)?;
        Ok(Attachment {
            blob_id: fields.blob_id,
            key: fields.key,
            digest: fields.digest,
            size: fields.size,
            media_type: fields.media_type,
            name: fields.name,
            width: fields.width,
            height: fields.height,
            duration_ms: fields.duration_ms,
            waveform: fields.waveform,
            thumbnail: fields.thumbnail,
            alt: fields.alt,
            document: document.flatten(),
            progressive_v1: progressive.flatten(),
        })
    }
}

/// A `document` value: an object whose one `long_form` is `true` is a long
/// form, and a whole `pages` or a string `cover` is kept for receiving to
/// check. Any other value, a repeated key or a field of the wrong type is
/// no meta at all.
struct Meta(Option<DocumentMeta>);

impl<'de> Deserialize<'de> for Meta {
    fn deserialize<D: Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
        decoder.deserialize_any(MetaVisitor)
    }
}

struct MetaVisitor;

impl<'de> Visitor<'de> for MetaVisitor {
    type Value = Meta;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a document meta")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Meta, A::Error> {
        let (mut long_form, mut pages, mut cover) = (None, None, None);
        let mut repeated = false;
        while let Some(key) = map.next_key::<String>()? {
            let slot = match key.as_str() {
                "long_form" => &mut long_form,
                "pages" => &mut pages,
                "cover" => &mut cover,
                _ => {
                    map.next_value::<IgnoredAny>()?;
                    continue;
                }
            };
            let value = map.next_value::<serde_json::Value>()?;
            repeated |= slot.replace(value).is_some();
        }
        use serde_json::Value;
        let pages = match pages {
            None => None,
            // A negative count, `-0`, or a whole one past what an integer
            // holds has the right type and the wrong range: only the count
            // is dropped. A fraction is the wrong type.
            Some(Value::Number(count))
                if count.is_i64() || count.is_u64() || past_integers(&count) =>
            {
                Some(count.as_u64().unwrap_or(0))
            }
            Some(_) => return Ok(Meta(None)),
        };
        let cover = match cover {
            None => None,
            Some(Value::String(cover)) => Some(cover),
            Some(_) => return Ok(Meta(None)),
        };
        let long_form = match long_form {
            None => false,
            Some(Value::Bool(claimed)) => claimed,
            Some(_) => return Ok(Meta(None)),
        };
        let meta = DocumentMeta {
            long_form,
            pages,
            cover,
        };
        Ok(Meta((!repeated && !meta.is_empty()).then_some(meta)))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Meta, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(Meta(None))
    }

    fn visit_some<D: Deserializer<'de>>(self, decoder: D) -> Result<Meta, D::Error> {
        decoder.deserialize_any(self)
    }

    fn visit_none<E>(self) -> Result<Meta, E> {
        Ok(Meta(None))
    }

    fn visit_unit<E>(self) -> Result<Meta, E> {
        Ok(Meta(None))
    }

    fn visit_bool<E>(self, _: bool) -> Result<Meta, E> {
        Ok(Meta(None))
    }

    fn visit_i64<E>(self, _: i64) -> Result<Meta, E> {
        Ok(Meta(None))
    }

    fn visit_u64<E>(self, _: u64) -> Result<Meta, E> {
        Ok(Meta(None))
    }

    fn visit_f64<E>(self, _: f64) -> Result<Meta, E> {
        Ok(Meta(None))
    }

    fn visit_str<E>(self, _: &str) -> Result<Meta, E> {
        Ok(Meta(None))
    }
}

/// Whether a number that is neither a `u64` nor an `i64` was written as
/// an integer: `-0`, or one past either range. The envelope reaches this
/// reader through serde's buffered content (its body is a flattened,
/// tagged enum), so the token's text is gone; serde_json gives these
/// literals, and no other integer, as floats. Such a float is whole, and
/// beyond `u64` above or at or below `i64::MIN`, where every float is.
/// The same value spelled with a fraction or an exponent reads the same:
/// it drops only the count, never the cover.
fn past_integers(count: &serde_json::Number) -> bool {
    const TWO_64: f64 = 18_446_744_073_709_551_616.0;
    const MINUS_TWO_63: f64 = -9_223_372_036_854_775_808.0;
    count.as_f64().is_some_and(|value| {
        value.to_bits() == (-0.0f64).to_bits() || value <= MINUS_TWO_63 || TWO_64 <= value
    })
}

fn optional_text<'de, D: Deserializer<'de>>(decoder: D) -> Result<Option<String>, D::Error> {
    Ok(match serde_json::Value::deserialize(decoder)? {
        serde_json::Value::String(text) => Some(text),
        _ => None,
    })
}

#[cfg(test)]
mod progressive_tests;
