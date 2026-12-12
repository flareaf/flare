//! A text's `link_preview` (envelopes.md E11) never costs every reader the
//! text: whatever it holds, the body is read without it, in either build.

use super::super::*;

#[test]
fn a_text_survives_any_link_preview() -> Result<(), serde_json::Error> {
    for preview in [
        r#"{"v":1,"url":"https://a.example-site.net/x","occurrence":18446744073709551616}"#,
        r#"{"v":9,"title":[1e400]}"#,
        r#""not an object""#,
        "null",
    ] {
        let wire = format!(
            r#"{{"v":1,"id":"id","sent_at":7,"kind":"text","body":"hi https://a.example-site.net/x","link_preview":{preview}}}"#
        );
        let envelope = Envelope::from_bytes(wire.as_bytes())?;
        assert!(
            matches!(&envelope.body, Body::Text { body, .. } if body.starts_with("hi ")),
            "{wire}"
        );
    }
    Ok(())
}
