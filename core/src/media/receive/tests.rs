//! A malformed second file cannot publish the caption or the first file
//! (docs/guidelines/envelopes.md E1, E2; docs/guidelines/delivery.md D11–D13).

use super::*;
use crate::codec::b64url;
use crate::store::chats;
use crate::store::history::rows::tests::{AUTHOR, GROUP, id, store as fixture};

fn pointer() -> Attachment {
    Attachment {
        blob_id: GROUP.into(),
        key: b64url(&[1; 32]),
        digest: b64url(&[2; 32]),
        size: 84,
        media_type: "application/octet-stream".into(),
        name: Some(" Launch\u{200b} notes ".into()),
        width: None,
        height: None,
        duration_ms: None,
        waveform: None,
        thumbnail: None,
        alt: None,
        document: None,
        progressive_v1: None,
    }
}

#[test]
fn malformed_media_never_partially_enters_the_timeline() -> Result<(), StoreError> {
    let mut conn = fixture()?;
    let chat = chats::by_id(&conn, "local")?.ok_or(StoreError::Db)?;
    let author = || Author {
        id: id(3),
        sender: &AUTHOR,
        state: State::Received,
        at: 123,
        text_format: None,
    };
    let media = |second| Media {
        attachments: vec![pointer(), second],
        caption: Some("Both files".into()),
        reply_to: None,
        forwarded: false,
        mentions: Vec::new(),
    };
    let invalid = [
        Attachment {
            key: b64url(&[1; 31]),
            ..pointer()
        },
        Attachment {
            digest: format!("{}=", b64url(&[2; 32])),
            ..pointer()
        },
        Attachment {
            size: MAX_SEALED,
            ..pointer()
        },
        Attachment {
            media_type: "image/png\r\n".into(),
            ..pointer()
        },
        Attachment {
            name: Some("../elsewhere".into()),
            ..pointer()
        },
    ];
    for attachment in invalid {
        let tx = conn.transaction()?;
        assert!(store(&tx, &chat, author(), media(attachment))?.is_none());
        tx.commit()?;
        assert!(messages::get(&conn, &chat.id, &id(3))?.is_none());
        assert!(attachments::files(&conn, &chat.id, &id(3))?.is_empty());
    }

    let tx = conn.transaction()?;
    let large = Attachment {
        size: 32 * 1024 * 1024,
        ..pointer()
    };
    store(&tx, &chat, author(), media(large))?;
    tx.commit()?;
    let (first, second) = (
        attachments::for_message(&conn, &chat.id, &id(3), 0)?.ok_or(StoreError::Db)?,
        attachments::for_message(&conn, &chat.id, &id(3), 1)?.ok_or(StoreError::Db)?,
    );
    assert_eq!(first.0.name, "Launch notes");
    assert_eq!(first.1.digest, Some([2; 32]));
    assert_eq!(second.0.size, 32 * 1024 * 1024);
    assert!(attachments::for_message(&conn, "other-room", &id(3), 0)?.is_none());
    Ok(())
}

#[test]
fn a_bad_blob_address_keeps_the_caption_and_other_file() -> Result<(), StoreError> {
    let mut conn = fixture()?;
    let chat = chats::by_id(&conn, "local")?.ok_or(StoreError::Db)?;
    let message_id = id(3);
    let tx = conn.transaction()?;
    let row = store(
        &tx,
        &chat,
        Author {
            id: message_id.clone(),
            sender: &AUTHOR,
            state: State::Received,
            at: 123,
            text_format: None,
        },
        Media {
            attachments: vec![
                pointer(),
                Attachment {
                    blob_id: format!("{GROUP}/extra"),
                    ..pointer()
                },
            ],
            caption: Some("Two files".into()),
            reply_to: None,
            forwarded: false,
            mentions: Vec::new(),
        },
    )?
    .ok_or(StoreError::Db)?;
    assert_eq!(row.message.text, "Two files");
    let attachments = attachments::views(&tx, &chat.id, &message_id)?;
    assert_eq!(
        attachments[0].state,
        crate::outcome::AttachmentState::Remote
    );
    assert_eq!(attachments[1].state, crate::outcome::AttachmentState::Gone);
    assert!(attachments::for_message(&tx, &chat.id, &message_id, 1)?.is_none());
    tx.commit()?;
    Ok(())
}

#[test]
fn a_bad_description_drops_only_itself() -> Result<(), StoreError> {
    let mut conn = fixture()?;
    let chat = chats::by_id(&conn, "local")?.ok_or(StoreError::Db)?;
    let message_id = id(4);
    let photo = |alt: Option<String>| Attachment {
        media_type: "image/jpeg".into(),
        alt,
        ..pointer()
    };
    let attachments = vec![
        photo(None),
        photo(Some(
            "x".repeat(crate::media::intake_api::MAX_ALT_BYTES + 1),
        )),
        photo(Some(" \u{202e}A dog\u{200b} on a beach ".into())),
        // A description belongs to a picture only.
        Attachment {
            alt: Some("Not a picture".into()),
            ..pointer()
        },
        photo(Some(" \n ".into())),
        // An image type no reader draws is a file, and takes none either.
        Attachment {
            media_type: "image/x-unknown".into(),
            alt: Some("Unknown format".into()),
            ..pointer()
        },
        Attachment {
            media_type: "IMAGE/GIF".into(),
            alt: Some("A loop".into()),
            ..pointer()
        },
    ];
    let tx = conn.transaction()?;
    store(
        &tx,
        &chat,
        Author {
            id: message_id.clone(),
            sender: &AUTHOR,
            state: State::Received,
            at: 123,
            text_format: None,
        },
        Media {
            attachments,
            caption: Some("Seven files".into()),
            reply_to: None,
            forwarded: false,
            mentions: Vec::new(),
        },
    )?
    .ok_or(StoreError::Db)?;
    let views = attachments::views(&tx, &chat.id, &message_id)?;
    let alts: Vec<_> = views.iter().map(|view| view.alt.as_deref()).collect();
    assert_eq!(
        alts,
        [
            None,
            None,
            Some(" A dog on a beach "),
            None,
            None,
            None,
            Some("A loop")
        ]
    );
    tx.commit()?;

    // A description that is not text never hides its message.
    let wire = r#"{"blob_id":"b","key":"k","digest":"d","size":1,"media_type":"image/png",
        "name":null,"width":null,"height":null,"duration_ms":null,"waveform":null,
        "thumbnail":null,"alt":{"html":"<b>"}}"#;
    let parsed: Attachment = serde_json::from_str(wire).map_err(|_| StoreError::Db)?;
    assert_eq!(parsed.alt, None);
    Ok(())
}

/// E10: only one claimed `text/markdown` file under a v1 caption is a long
/// form; anything else is ordinary media, and none loses its message.
#[test]
fn a_long_form_claim_needs_its_conditions() -> Result<(), StoreError> {
    let mut conn = fixture()?;
    let chat = chats::by_id(&conn, "local")?.ok_or(StoreError::Db)?;
    let markdown = || Attachment {
        media_type: "text/markdown".into(),
        name: Some("Spec.md".into()),
        document: Some(crate::content::DocumentMeta {
            long_form: true,
            ..Default::default()
        }),
        ..pointer()
    };
    let cases = [
        (vec![markdown()], Some(1), "# Spec", Some(true)),
        (vec![markdown()], None, "# Spec", Some(false)),
        (vec![markdown()], Some(1), " \n ", Some(false)),
        (
            vec![Attachment {
                document: None,
                ..markdown()
            }],
            Some(1),
            "# Spec",
            Some(false),
        ),
        (vec![markdown(), markdown()], Some(1), "# Spec", Some(false)),
        (
            vec![Attachment {
                media_type: "text/plain".into(),
                ..markdown()
            }],
            Some(1),
            "# Spec",
            None,
        ),
    ];
    for (number, (files, text_format, caption, long_form)) in cases.into_iter().enumerate() {
        let message_id = id(10 + number as u8);
        let tx = conn.transaction()?;
        store(
            &tx,
            &chat,
            Author {
                id: message_id.clone(),
                sender: &AUTHOR,
                state: State::Received,
                at: 123,
                text_format,
            },
            Media {
                attachments: files,
                caption: Some(caption.into()),
                reply_to: None,
                forwarded: false,
                mentions: vec!["someone".into()],
            },
        )?
        .ok_or(StoreError::Db)?;
        let views = attachments::views(&tx, &chat.id, &message_id)?;
        let found = views[0]
            .document
            .as_ref()
            .map(|document| document.long_form);
        assert_eq!(found, long_form, "case {number}");
        tx.commit()?;
    }
    Ok(())
}

/// E10: a mention notifies only on an accepted long form that is no
/// forward; an ordinary file, a malformed claim or a forward names no one.
#[test]
fn only_an_accepted_long_form_mentions() -> Result<(), StoreError> {
    let mut conn = fixture()?;
    let chat = chats::by_id(&conn, "local")?.ok_or(StoreError::Db)?;
    let me = [7; 32];
    let markdown = |long_form: bool| Attachment {
        media_type: "text/markdown".into(),
        name: Some("Spec.md".into()),
        document: long_form.then(|| crate::content::DocumentMeta {
            long_form,
            ..Default::default()
        }),
        ..pointer()
    };
    let cases = [
        (markdown(true), "# Spec", false, true),
        (markdown(false), "# Spec", false, false),
        (markdown(true), " \n ", false, false),
        (markdown(true), "# Spec", true, false),
    ];
    for (number, (file, caption, forwarded, named)) in cases.into_iter().enumerate() {
        let message_id = id(30 + number as u8);
        let tx = conn.transaction()?;
        notice(
            &tx,
            &chat,
            &me,
            Author {
                id: message_id.clone(),
                sender: &AUTHOR,
                state: State::Received,
                at: 123,
                text_format: Some(1),
            },
            Media {
                attachments: vec![file],
                caption: Some(caption.into()),
                reply_to: None,
                forwarded,
                mentions: vec![b64url(&me)],
            },
        )?;
        let row = messages::get(&tx, &chat.id, &message_id)?.ok_or(StoreError::Db)?;
        assert_eq!(row.message.mentions_me, named, "case {number}");
        tx.commit()?;
    }
    Ok(())
}

/// E12: commitments are optional metadata. Only an MP4's exact-length
/// commitments are kept, and only by a build that plays them; anything else
/// is dropped while the file itself is received as before.
#[test]
fn progressive_commitments_never_decide_whether_a_file_arrives() -> Result<(), StoreError> {
    let mut conn = fixture()?;
    let chat = chats::by_id(&conn, "local")?.ok_or(StoreError::Db)?;
    let video = |media_type: &str, commitments: Option<String>| Attachment {
        media_type: media_type.into(),
        progressive_v1: commitments,
        ..pointer()
    };
    // An 84-byte file seals into one group: one 32-byte commitment.
    let one = b64url(&[9; 32]);
    let cases = [
        (video("video/mp4", None), false),
        (video("video/mp4", Some(one.clone())), true),
        (video("VIDEO/MP4", Some(one.clone())), true),
        (video("video/mp4", Some(b64url(&[9; 64]))), false),
        (video("video/mp4", Some(format!("{one}="))), false),
        (video("video/mp4", Some(String::new())), false),
        (video("video/quicktime", Some(one)), false),
    ];
    for (number, (file, kept)) in cases.into_iter().enumerate() {
        let message_id = id(60 + number as u8);
        let tx = conn.transaction()?;
        let author = Author {
            id: message_id.clone(),
            sender: &AUTHOR,
            state: State::Received,
            at: 123,
            text_format: None,
        };
        let media = Media {
            attachments: vec![file],
            caption: None,
            reply_to: None,
            forwarded: false,
            mentions: Vec::new(),
        };
        assert!(store(&tx, &chat, author, media)?.is_some(), "case {number}");
        let stored: Option<Vec<u8>> = tx.query_row(
            "SELECT progressive FROM attachments WHERE (chat_id, message_id) = (?1, ?2)",
            rusqlite::params![chat.id, message_id],
            |row| row.get(0),
        )?;
        let expected = kept && cfg!(feature = "progressive-video");
        assert_eq!(stored.is_some(), expected, "case {number}");
        tx.commit()?;
    }
    Ok(())
}
