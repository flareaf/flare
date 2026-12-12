//! A PDF pointer's page count and cover, received
//! (docs/guidelines/envelopes.md E10; docs/guidelines/delivery.md D21).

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
        media_type: "application/pdf".into(),
        name: None,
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

/// E10: a PDF's page count and cover are kept only on a PDF and only in
/// range, each dropped alone; the file is always kept.
#[test]
fn a_pdf_meta_drops_only_what_is_wrong() -> Result<(), StoreError> {
    let mut conn = fixture()?;
    let chat = chats::by_id(&conn, "local")?.ok_or(StoreError::Db)?;
    let cover = "A".repeat(super::MAX_COVER);
    let pdf = |pages: Option<u64>, cover: Option<String>| Attachment {
        media_type: "application/pdf".into(),
        name: Some("Plan.pdf".into()),
        document: Some(crate::content::DocumentMeta {
            long_form: false,
            pages,
            cover,
        }),
        ..pointer()
    };
    let cases = [
        (
            pdf(Some(30), Some(cover.clone())),
            Some(30),
            Some(cover.as_str()),
        ),
        (pdf(None, None), None, None),
        (
            pdf(Some(0), Some(cover.clone())),
            None,
            Some(cover.as_str()),
        ),
        (pdf(Some(2001), None), None, None),
        (
            pdf(Some(2000), Some(format!("{cover}AAAA"))),
            Some(2000),
            None,
        ),
        (pdf(Some(3), Some("not base64url!".into())), Some(3), None),
        (
            Attachment {
                media_type: "application/zip".into(),
                ..pdf(Some(3), Some(cover.clone()))
            },
            None,
            None,
        ),
    ];
    for (number, (file, pages, cover)) in cases.into_iter().enumerate() {
        let message_id = id(50 + number as u8);
        let kind = file.media_type.clone();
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
                attachments: vec![file],
                caption: None,
                reply_to: None,
                forwarded: false,
                mentions: Vec::new(),
            },
        )?
        .ok_or(StoreError::Db)?;
        let views = attachments::views(&tx, &chat.id, &message_id)?;
        assert_eq!(views.len(), 1, "case {number}: the file stays");
        let document = views[0].document.as_ref();
        assert_eq!(document.and_then(|view| view.pages), pages, "case {number}");
        assert_eq!(
            document.and_then(|view| view.cover.as_deref()),
            cover,
            "case {number}"
        );
        assert_eq!(
            document.is_some(),
            kind == "application/pdf",
            "case {number}"
        );
        tx.commit()?;
    }
    Ok(())
}
