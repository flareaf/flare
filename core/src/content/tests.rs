//! Wire shapes of encrypted content (docs/guidelines/envelopes.md E1, E6).

use super::*;

mod link_preview;

#[test]
fn a_text_round_trips_and_an_unknown_kind_is_kept_apart() -> Result<(), serde_json::Error> {
    let text = Envelope::new(
        "id".into(),
        7,
        Body::Text {
            body: "hi".into(),
            reply_to: None,
            mentions: vec![],
            forwarded: false,
        },
    );
    assert_eq!(Envelope::from_bytes(&text.to_bytes()?)?, text);
    let later = br#"{"v":1,"id":"x","sent_at":1,"kind":"location"}"#;
    assert_eq!(Envelope::from_bytes(later)?.body, Body::Unsupported);
    Ok(())
}

#[test]
fn delete_from_my_devices_uses_the_account_wire_kind() -> Result<(), serde_json::Error> {
    let wire = br#"{"v":1,"id":"x","sent_at":1,"kind":"delete_for_me","targets":["original"]}"#;
    let envelope = Envelope::from_bytes(wire)?;
    assert_eq!(
        envelope.body,
        Body::DeleteForMe {
            targets: vec!["original".into()]
        }
    );
    assert_eq!(envelope.to_bytes()?, wire);
    Ok(())
}

#[test]
fn message_mutations_use_the_encrypted_content_wire_kinds() -> Result<(), serde_json::Error> {
    for wire in [
        &br#"{"v":1,"id":"e","sent_at":8,"kind":"edit","target":"old","body":"new text"}"#[..],
        &br#"{"v":1,"id":"r","sent_at":9,"kind":"retract","targets":["old"]}"#[..],
    ] {
        let decoded = Envelope::from_bytes(wire)?;
        assert!(matches!(
            decoded.body,
            Body::Edit { .. } | Body::Retract { .. }
        ));
        assert_eq!(decoded.to_bytes()?, wire);
    }
    Ok(())
}

#[test]
fn a_receipt_names_the_read_message_inside_mls() -> Result<(), serde_json::Error> {
    let wire = br#"{"v":1,"id":"r","sent_at":4,"kind":"receipt","read_through":"original"}"#;
    let decoded = Envelope::from_bytes(wire)?;
    assert_eq!(
        decoded.body,
        Body::Receipt {
            read_through: "original".into()
        }
    );
    assert_eq!(decoded.to_bytes()?, wire);
    Ok(())
}

#[test]
fn timer_accepts_an_explicit_duration_and_an_omitted_off_value() -> Result<(), serde_json::Error> {
    let on = br#"{"v":1,"id":"t","sent_at":4,"kind":"timer","seconds":604800}"#;
    let decoded = Envelope::from_bytes(on)?;
    assert_eq!(
        decoded.body,
        Body::Timer {
            seconds: Some(604_800)
        }
    );
    assert_eq!(decoded.to_bytes()?, on);
    let off = br#"{"v":1,"id":"t","sent_at":4,"kind":"timer"}"#;
    assert_eq!(
        Envelope::from_bytes(off)?.body,
        Body::Timer { seconds: None }
    );
    Ok(())
}

#[test]
fn reach_uses_the_documented_wire_names() -> Result<(), serde_json::Error> {
    let wire = br#"{"v":1,"id":"r","sent_at":7,"kind":"reach","contact_token":"selector@cell.test/secret"}"#;
    let reach = Envelope::from_bytes(wire)?;
    assert_eq!(
        reach.body,
        Body::Reach {
            contact_token: "selector@cell.test/secret".into(),
            generation: 0,
        }
    );
    assert_eq!(reach.to_bytes()?, wire);
    Ok(())
}

#[test]
fn a_working_report_does_not_clear_the_app() -> Result<(), serde_json::Error> {
    let working = Envelope::from_bytes(
        br#"{"v":1,"id":"r","sent_at":7,"kind":"agent_status","working":false}"#,
    )?;
    assert!(matches!(
        working.body,
        Body::AgentStatus {
            app: AppReport::Unchanged,
            ..
        }
    ));
    let sign_out = Envelope::from_bytes(
        br#"{"v":1,"id":"r","sent_at":7,"kind":"agent_status","working":false,"app":null}"#,
    )?;
    assert!(matches!(
        sign_out.body,
        Body::AgentStatus {
            app: AppReport::SignedOut,
            ..
        }
    ));
    assert_eq!(
        serde_json::to_value(sign_out)?["app"],
        serde_json::Value::Null
    );
    assert!(serde_json::to_value(working)?.get("app").is_none());
    Ok(())
}

/// E6: every shape a sender could give the marker reads without costing the
/// body; only an integer up to 255 is kept as sent.
#[test]
fn a_format_marker_is_read_tolerantly_and_never_costs_the_body() -> Result<(), serde_json::Error> {
    for (raw, marker) in [
        ("1", Some(1)),
        ("7", Some(7)),
        ("255", Some(255)),
        ("null", None),
        ("256", Some(0)),
        ("-1", Some(0)),
        ("18446744073709551616", Some(0)),
        ("1.0", Some(0)),
        ("1e400", Some(0)),
        ("-1e400", Some(0)),
        ("1e-400", Some(0)),
        ("[1e400, {\"a\": -1e400}]", Some(0)),
        ("true", Some(0)),
        (r#""1""#, Some(0)),
        ("[1, [2]]", Some(0)),
        (r#"{"v":{"w":1}}"#, Some(0)),
    ] {
        for wire in [
            format!(
                r#"{{"v":1,"id":"x","sent_at":1,"text_format":{raw},"kind":"text","body":"**hi**"}}"#
            ),
            format!(
                r#"{{"v":1,"id":"x","sent_at":1,"kind":"edit","target":"t","body":"**hi**","text_format":{raw}}}"#
            ),
        ] {
            let envelope = Envelope::from_bytes(wire.as_bytes())?;
            assert_eq!(envelope.text_format, marker, "{wire}");
            assert!(
                matches!(&envelope.body, Body::Text { body, .. } | Body::Edit { body, .. } if body == "**hi**"),
                "{wire}"
            );
        }
    }
    let unmarked = br#"{"v":1,"id":"x","sent_at":1,"kind":"text","body":"hi"}"#;
    assert_eq!(Envelope::from_bytes(unmarked)?.text_format, None);
    Ok(())
}

/// E6: a marker given twice is unknown, so the text keeps its body; a
/// repeated required field or body field is still refused.
#[test]
fn a_repeated_marker_is_unknown_and_required_fields_stay_strict() -> Result<(), serde_json::Error> {
    for wire in [
        r#"{"v":1,"id":"x","sent_at":1,"text_format":1,"text_format":1,"kind":"text","body":"**hi**"}"#,
        r#"{"v":1,"id":"x","text_format":null,"sent_at":1,"kind":"edit","target":"t","body":"**hi**","text_format":1}"#,
    ] {
        let envelope = Envelope::from_bytes(wire.as_bytes())?;
        assert_eq!(envelope.text_format, Some(0), "{wire}");
        assert!(
            matches!(&envelope.body, Body::Text { body, .. } | Body::Edit { body, .. } if body == "**hi**"),
            "{wire}"
        );
    }
    for wire in [
        r#"{"v":1,"v":1,"id":"x","sent_at":1,"kind":"text","body":"hi"}"#,
        r#"{"v":1,"id":"x","id":"y","sent_at":1,"kind":"text","body":"hi"}"#,
        r#"{"v":1,"id":"x","sent_at":1,"sent_at":2,"kind":"text","body":"hi"}"#,
        r#"{"v":1,"id":"x","sent_at":1,"kind":"text","body":"hi","body":"ho"}"#,
        r#"{"id":"x","sent_at":1,"kind":"text","body":"hi"}"#,
        r#"{"v":1,"id":"x","sent_at":1,"kind":"text"}"#,
    ] {
        assert!(Envelope::from_bytes(wire.as_bytes()).is_err(), "{wire}");
    }
    Ok(())
}

/// E6: the body is read by the typed reader from the JSON as sent, so a
/// key repeated inside it, at any depth, is refused with or without a
/// marker, as before the marker existed.
#[test]
fn a_repeated_nested_key_is_refused_with_or_without_a_marker() {
    let attachment =
        r#"{"blob_id":"b","key":"k","digest":"d","size":1,"size":2,"media_type":"image/png"}"#;
    for marker in ["", r#""text_format":1,"#] {
        for wire in [
            format!(
                r#"{{"v":1,"id":"x","sent_at":1,{marker}"kind":"media","attachments":[{attachment}]}}"#
            ),
            format!(
                r#"{{"v":1,"id":"x","sent_at":1,{marker}"kind":"text","body":"hi","body":"ho"}}"#
            ),
        ] {
            assert!(Envelope::from_bytes(wire.as_bytes()).is_err(), "{wire}");
        }
        let single = attachment.replace(r#""size":2,"#, "");
        let wire = format!(
            r#"{{"v":1,"id":"x","sent_at":1,{marker}"kind":"media","attachments":[{single}]}}"#
        );
        assert!(
            matches!(Envelope::from_bytes(wire.as_bytes()), Ok(Envelope { body: Body::Media(media), .. }) if media.attachments[0].size == 1),
            "{wire}"
        );
    }
}

/// E6: an unmarked send has the shape it had, and a reader from before the
/// marker reads the same source from a marked text, edit and caption, the
/// destination of a labeled link included.
#[test]
fn an_older_reader_reads_the_source_of_a_marked_envelope() -> Result<(), serde_json::Error> {
    /// The envelope as releases before E6 decode it, frozen here.
    #[derive(Debug, PartialEq, serde::Deserialize)]
    struct Older {
        v: u8,
        id: String,
        sent_at: u64,
        #[serde(flatten)]
        body: OlderBody,
    }
    #[derive(Debug, PartialEq, serde::Deserialize)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    enum OlderBody {
        Text { body: String },
        Edit { target: String, body: String },
        Media { caption: Option<String> },
    }

    let source = "# Plan\n- see [the site](https://example.org/a)\n";
    let text = Envelope::new(
        "id".into(),
        7,
        Body::Text {
            body: source.into(),
            reply_to: None,
            mentions: vec![],
            forwarded: false,
        },
    );
    assert_eq!(
        serde_json::to_value(&text)?,
        serde_json::json!({"v":1,"id":"id","sent_at":7,"kind":"text",
            "body":source,"reply_to":null,"mentions":[],"forwarded":false})
    );
    let edit = Envelope::new(
        "id".into(),
        7,
        Body::Edit {
            target: "t".into(),
            body: source.into(),
        },
    );
    let media = Envelope::new(
        "id".into(),
        7,
        Body::Media(Media {
            attachments: vec![],
            caption: Some(source.into()),
            reply_to: None,
            forwarded: false,
            mentions: Vec::new(),
        }),
    );
    let expected = [
        OlderBody::Text {
            body: source.into(),
        },
        OlderBody::Edit {
            target: "t".into(),
            body: source.into(),
        },
        OlderBody::Media {
            caption: Some(source.into()),
        },
    ];
    for (envelope, body) in [text, edit, media].into_iter().zip(expected) {
        let marked = envelope.with_format(Some(crate::text::format::TextFormat::V1));
        let bytes = marked.to_bytes()?;
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes)?["text_format"],
            1
        );
        assert_eq!(Envelope::from_bytes(&bytes)?, marked);
        assert_eq!(
            serde_json::from_slice::<Older>(&bytes)?,
            Older {
                v: 1,
                id: "id".into(),
                sent_at: 7,
                body,
            }
        );
    }
    Ok(())
}

/// E10: a document's meta is read tolerantly. Absent, malformed or with
/// fields this release does not know, the media is kept; an old-shape
/// pointer round-trips unchanged, with no meta and no mentions written.
#[test]
fn a_document_meta_never_costs_the_media() -> Result<(), serde_json::Error> {
    let wire = |document: &str| {
        format!(
            r#"{{"v":1,"id":"x","sent_at":1,"text_format":1,"kind":"media","caption":"Open",
            "attachments":[{{"blob_id":"b","key":"k","digest":"d","size":1,
            "media_type":"text/markdown"{document}}}]}}"#
        )
    };
    let cases = [
        ("", None),
        (r#","document":{"long_form":true}"#, Some(true)),
        (r#","document":{"long_form":true,"pages":3}"#, Some(true)),
        (r#","document":{"long_form":"yes"}"#, None),
        // A PDF's fields are kept for receiving to check; one of the wrong
        // type drops the meta, never the media.
        (r#","document":{"pages":3,"cover":"AAAA"}"#, Some(false)),
        (r#","document":{"pages":-3}"#, Some(false)),
        // A count past any integer, or -0, drops only the count: the cover
        // stays.
        (r#","document":{"pages":1e30,"cover":"AAAA"}"#, Some(false)),
        (r#","document":{"pages":-0,"cover":"AAAA"}"#, Some(false)),
        (
            r#","document":{"cover":"AAAA","pages":-9223372036854775809}"#,
            Some(false),
        ),
        (r#","document":{"long_form":true,"pages":"3"}"#, None),
        (r#","document":{"long_form":true,"pages":2.5}"#, None),
        (r#","document":{"long_form":true,"cover":7}"#, None),
        (r#","document":{"pages":3,"pages":4}"#, None),
        (r#","document":{"long_form":false}"#, None),
        (r#","document":[1,2]"#, None),
        (r#","document":null"#, None),
        (r#","document":7"#, None),
        // Repeated at either level: no meta, and the media stays.
        (
            r#","document":{"long_form":true},"document":{"long_form":true}"#,
            None,
        ),
        (r#","document":{"long_form":true,"long_form":true}"#, None),
        (r#","document":{"long_form":false,"long_form":true}"#, None),
    ];
    for (document, long_form) in cases {
        let wire = wire(document);
        let Envelope {
            body: Body::Media(media),
            ..
        } = Envelope::from_bytes(wire.as_bytes())?
        else {
            return Err(serde::de::Error::custom(format!("media lost: {wire}")));
        };
        assert_eq!(media.caption.as_deref(), Some("Open"), "{wire}");
        assert_eq!(media.attachments[0].media_type, "text/markdown", "{wire}");
        let meta = media.attachments[0].document.as_ref();
        assert_eq!(meta.map(|meta| meta.long_form), long_form, "{wire}");
        if document.contains("AAAA") {
            assert_eq!(meta.and_then(|meta| meta.cover.as_deref()), Some("AAAA"));
        }
    }
    let old = wire("");
    let decoded = Envelope::from_bytes(old.as_bytes())?;
    let again = serde_json::from_slice::<serde_json::Value>(&decoded.to_bytes()?)?;
    assert!(again["attachments"][0].get("document").is_none());
    assert!(again.get("mentions").is_none());
    assert_eq!(Envelope::from_bytes(&decoded.to_bytes()?)?, decoded);
    Ok(())
}
