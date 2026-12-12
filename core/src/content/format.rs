//! The optional `text_format` marker beside a text, edit or caption, and
//! the envelope reader that keeps a strange marker from costing a message
//! its body (docs/guidelines/envelopes.md E6; docs/guidelines/text.md T5).

use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;

use super::{Body, Envelope};

/// What any present value this release cannot read is kept as: a marker
/// that names no known format, so the text shows literally.
const UNKNOWN: u8 = 0;

/// The envelope as the derived reader would read it: `v`, `id` and
/// `sent_at` required once each, and every other key handed, as the exact
/// JSON it was sent as, to the typed body reader, so a repeated key at any
/// depth is refused as before. Only `text_format` is read by [`hint`], and
/// a marker given more than once is unknown rather than an error that
/// would drop the text. Envelopes are read from bytes (`from_bytes`), so
/// every value is borrowed raw JSON.
impl<'de> Deserialize<'de> for Envelope {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Envelope, D::Error> {
        deserializer.deserialize_map(Wire)
    }
}

struct Wire;

impl<'de> Visitor<'de> for Wire {
    type Value = Envelope;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("an envelope")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Envelope, A::Error> {
        let (mut v, mut id, mut sent_at) = (None, None, None);
        let mut text_format: Option<Option<u8>> = None;
        let mut review_of: Option<Option<String>> = None;
        #[cfg(feature = "private-link-previews")]
        let mut link_preview: Option<Option<crate::previews::snapshot::LinkPreview>> = None;
        let mut body = String::from("{");
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "v" => once(&mut v, map.next_value()?, "v")?,
                "id" => once(&mut id, map.next_value()?, "id")?,
                "sent_at" => once(&mut sent_at, map.next_value()?, "sent_at")?,
                "text_format" => {
                    let raw: &RawValue = map.next_value()?;
                    text_format = Some(match text_format {
                        Some(_) => Some(UNKNOWN),
                        None => hint(raw.get()),
                    });
                }
                "review_of" => {
                    let raw: &RawValue = map.next_value()?;
                    let named = serde_json::from_str::<String>(raw.get()).ok();
                    review_of = Some(review_of.map_or(named, |_| None));
                }
                // E11: kept apart from the body in every build, so nothing in
                // it can cost the text. Only the private build reads it; a
                // snapshot it cannot read, or one given twice, is absent.
                "link_preview" => {
                    let raw: &RawValue = map.next_value()?;
                    #[cfg(feature = "private-link-previews")]
                    {
                        let read = crate::previews::snapshot::LinkPreview::read(raw.get());
                        link_preview = Some(link_preview.map_or(read, |_| None));
                    }
                    #[cfg(not(feature = "private-link-previews"))]
                    let _ = raw;
                }
                _ => {
                    let raw: &RawValue = map.next_value()?;
                    if body.len() > 1 {
                        body.push(',');
                    }
                    body.push_str(&serde_json::to_string(&key).map_err(de::Error::custom)?);
                    body.push(':');
                    body.push_str(raw.get());
                }
            }
        }
        body.push('}');
        let body: Body = serde_json::from_str(&body).map_err(de::Error::custom)?;
        Ok(Envelope {
            v: v.ok_or_else(|| de::Error::missing_field("v"))?,
            id: id.ok_or_else(|| de::Error::missing_field("id"))?,
            sent_at: sent_at.ok_or_else(|| de::Error::missing_field("sent_at"))?,
            text_format: text_format.flatten(),
            review_of: review_of.flatten(),
            #[cfg(feature = "private-link-previews")]
            link_preview: link_preview
                .flatten()
                .filter(|_| matches!(body, Body::Text { .. })),
            body,
        })
    }
}

fn once<T, E: de::Error>(slot: &mut Option<T>, value: T, name: &'static str) -> Result<(), E> {
    match slot.replace(value) {
        Some(_) => Err(E::duplicate_field(name)),
        None => Ok(()),
    }
}

/// The marker, read from its raw JSON without decoding any number: plain
/// digits up to 255 are kept as sent, null is no marker, and anything else
/// (a larger, negative, fractional or exponent number such as `1e400`, a
/// string, a list, an object) is an unknown marker. It never fails, so a
/// strange marker cannot cost a message its body.
fn hint(raw: &str) -> Option<u8> {
    match raw.trim() {
        "null" => None,
        digits if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) => {
            Some(digits.parse().unwrap_or(UNKNOWN))
        }
        _ => Some(UNKNOWN),
    }
}
