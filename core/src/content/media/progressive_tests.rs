//! The optional progressive_v1 pointer field (docs/guidelines/envelopes.md
//! E12): read on its own, never at the cost of the media, and omitted when
//! absent so a pointer without it is the legacy one byte for byte.

use crate::content::{Body, Envelope};

fn wire(extra: &str) -> String {
    format!(
        r#"{{"v":1,"id":"x","sent_at":1,"kind":"media","caption":null,
        "attachments":[{{"blob_id":"b","key":"k","digest":"d","size":1,
        "media_type":"video/mp4"{extra}}}]}}"#
    )
}

#[test]
fn a_malformed_or_repeated_commitment_is_none_and_the_media_stays() -> Result<(), serde_json::Error>
{
    let cases = [
        ("", None),
        (r#","progressive_v1":"AAAA""#, Some("AAAA")),
        (r#","progressive_v1":7"#, None),
        (r#","progressive_v1":null"#, None),
        (r#","progressive_v1":["AAAA"]"#, None),
        (r#","progressive_v1":"AAAA","progressive_v1":"AAAA""#, None),
    ];
    for (extra, expected) in cases {
        let wire = wire(extra);
        let Envelope {
            body: Body::Media(media),
            ..
        } = Envelope::from_bytes(wire.as_bytes())?
        else {
            return Err(serde::de::Error::custom(format!("media lost: {wire}")));
        };
        let file = &media.attachments[0];
        assert_eq!(file.media_type, "video/mp4", "{wire}");
        assert_eq!(file.progressive_v1.as_deref(), expected, "{wire}");
    }
    let legacy = Envelope::from_bytes(wire("").as_bytes())?;
    let again = serde_json::from_slice::<serde_json::Value>(&legacy.to_bytes()?)?;
    assert!(again["attachments"][0].get("progressive_v1").is_none());
    Ok(())
}
