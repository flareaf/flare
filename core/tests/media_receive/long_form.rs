//! A long form through the real media path: one message, a v1 excerpt
//! over one encrypted `text/markdown` file, read back as pages
//! (docs/guidelines/envelopes.md E10; docs/guidelines/text.md T6;
//! docs/guidelines/delivery.md D11–D13).

use flare_core::document::long_form_view;
use flare_core::outcome::{
    AttachmentState, ChatLink, DocumentCopy, DocumentFind, DocumentKind, DocumentOpen,
    DocumentPage, DocumentView, ForwardMedia, LongFormView, MediaBegin, MediaFinish, MessageState,
    Network, PutChunk, SendLongForm, SendMedia, SetNetwork, StoreDraft, TextBlock, TextFormat,
};
use flare_core::{Core, MediaMeta};
use rusqlite::OpenFlags;

use super::fixture::{Pair, local_db, timeline, wait_attachment, wait_received};
use crate::support::people::{connect, create_account};
use crate::support::{Cell, Device, eventually};

/// About 40 KB of a spec: headings, prose, a fenced block and links.
fn spec() -> String {
    let mut text = String::from("# Delivery spec\n\nWhy the postman never reads the post.\n\n");
    for section in 0..40 {
        text.push_str(&format!("## Section {section}\n\n"));
        for line in 0..6 {
            text.push_str(&format!(
                "Line {line} of section {section} explains a rule, see https://example.com/s{section}.\n"
            ));
        }
        text.push_str("\n```rust\nfn rule() -> bool {\n    true\n}\n```\n\n");
    }
    text
}

/// Saves `text` as the chat's draft and answers its revision.
async fn stored(core: &Core, chat: &str, text: &str) -> u64 {
    match core.store_draft(chat, 0, text, None, &[], None).await {
        StoreDraft::Ok { revision } => revision,
        StoreDraft::Conflict { revision } => {
            let StoreDraft::Ok { revision } = core
                .store_draft(chat, revision, text, None, &[], None)
                .await
            else {
                panic!("the draft was not stored");
            };
            revision
        }
        other => panic!("the draft was not stored: {other:?}"),
    }
}

async fn send(core: &Core, chat: &str, text: &str) -> String {
    let revision = stored(core, chat, text).await;
    let outcome = core.send_long_form(chat, revision).await;
    let SendLongForm::Queued { message, .. } = outcome else {
        panic!("the long form was not queued: {outcome:?}");
    };
    message.id
}

fn excerpt(text: &str) -> String {
    match long_form_view(text) {
        LongFormView::Ok { excerpt, .. } => excerpt,
        other => panic!("a long form: {other:?}"),
    }
}

fn long_form(verified: bool) -> Option<DocumentView> {
    Some(DocumentView {
        kind: DocumentKind::Markdown,
        long_form: verified,
        pages: None,
        cover: None,
    })
}

#[tokio::test]
async fn long_form_round_trips_excerpt_and_document() {
    let pair = Pair::start().await;
    let core = &pair.ben.core;
    assert_eq!(core.set_network(Network::Wifi).await, SetNetwork::Ok);
    let text = spec();
    let opening = excerpt(&text);
    let revision = stored(&pair.ana.core, &pair.from, &text).await;
    let SendLongForm::Queued { message, .. } =
        pair.ana.core.send_long_form(&pair.from, revision).await
    else {
        panic!("the long form was not queued");
    };
    let id = message.id;
    // The same revision again, as after a crash: the same message answers,
    // nothing is sent twice, and the draft stays spent.
    assert!(matches!(
        pair.ana.core.send_long_form(&pair.from, revision).await,
        SendLongForm::Queued { message, .. } if message.id == id
    ));
    let sent = timeline(&pair.ana.core, &pair.from).await;
    assert_eq!(
        sent.iter()
            .filter(|message| !message.attachments.is_empty())
            .count(),
        1
    );
    let short = stored(&pair.ana.core, &pair.from, "A message fits").await;
    assert_eq!(
        pair.ana.core.send_long_form(&pair.from, short).await,
        SendLongForm::NotLong,
        "the draft is kept, to send as text"
    );

    let message = wait_attachment(core, &pair.to, &id, 0, AttachmentState::Cached).await;
    assert_eq!(message.text, opening, "readers see the excerpt as the text");
    assert_eq!(message.text_format, Some(TextFormat::V1));
    assert_eq!(message.attachments.len(), 1);
    let file = &message.attachments[0];
    assert_eq!(file.media_type, "text/markdown");
    assert_eq!(file.name.as_deref(), Some("Delivery spec.md"));
    assert_eq!(file.document, long_form(true));

    let DocumentOpen::Ok {
        kind,
        title,
        pages,
        outline,
        bytes,
        notices,
    } = core.document_open(&pair.to, &id, 0).await
    else {
        panic!("the reader opens the cached document");
    };
    assert!(notices.is_empty());
    assert_eq!(kind, DocumentKind::Markdown);
    assert_eq!(title, "Delivery spec");
    assert!(pages > 1, "{pages} pages");
    // The file holds the cleaned source: trailing blank lines are gone (T2).
    let cleaned = text.trim_end();
    assert_eq!(bytes, cleaned.len() as u64);
    assert_eq!(outline.len(), 41);
    let last = outline.last().unwrap();
    assert_eq!(last.text, "Section 39");

    let DocumentPage::Ok {
        text: page,
        blocks,
        links,
        ..
    } = core.document_page(&pair.to, &id, 0, last.page).await
    else {
        panic!("a page");
    };
    assert!(page.contains("Section 39"));
    assert!(matches!(
        blocks[last.block as usize],
        TextBlock::Heading { level: 2, .. }
    ));
    assert!(blocks.iter().any(|block| matches!(
        block,
        TextBlock::Code { language: Some(language), .. } if language == "rust"
    )));
    let link = links.first().expect("a page link");
    assert!(matches!(
        core.chat_link(&link.target).await,
        ChatLink::Current { .. }
    ));
    assert!(matches!(
        core.document_page(&pair.to, &id, 0, pages).await,
        DocumentPage::NotFound
    ));

    let DocumentFind::Ok { hits, truncated } =
        core.document_find(&pair.to, &id, 0, "SECTION 7").await
    else {
        panic!("find");
    };
    assert!(!truncated);
    // The heading and the six lines that name section 7, case-folded.
    assert_eq!(hits.len(), 7);
    assert_eq!(
        core.document_copy_source(&pair.to, &id, 0)
            .await
            .map(|source| source.as_str() == cleaned),
        Ok(true)
    );
    // The sender's own copy is its source, already verified.
    let mine = timeline(&pair.ana.core, &pair.from).await;
    let sent = mine.iter().find(|message| message.id == id).unwrap();
    assert_eq!(sent.attachments[0].document, long_form(true));
}

#[tokio::test]
async fn mismatched_excerpt_is_an_ordinary_caption() {
    let pair = Pair::start().await;
    let core = &pair.ben.core;
    assert_eq!(core.set_network(Network::Cellular).await, SetNetwork::Ok);
    let id = send(&pair.ana.core, &pair.from, &spec()).await;
    let held = wait_received(core, &pair.to, &id).await;
    assert_eq!(held.attachments[0].state, AttachmentState::Remote);
    assert_eq!(held.attachments[0].document, long_form(true), "claimed");

    // A modified sender's caption that is no opening of its file.
    assert_eq!(
        local_db(&pair.receiver, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .execute(
                "UPDATE messages SET text = 'Trust me, the file says this' WHERE chat_id = ?1 AND id = ?2",
                (&pair.to, &id),
            )
            .unwrap(),
        1
    );
    core.download_attachment(&pair.to, &id, 0).await;
    let settled = wait_attachment(core, &pair.to, &id, 0, AttachmentState::Cached).await;
    assert_eq!(settled.attachments[0].document, long_form(false));
    assert!(matches!(
        core.document_open(&pair.to, &id, 0).await,
        DocumentOpen::Ok { .. }
    ));
}

#[tokio::test]
async fn media_off_refuses_long_form() {
    let cell = Cell::start_with(&[("FLARE_MEDIA", "off")]).await;
    let (ana, ben) = (
        Device::new(&cell.addr).start(),
        Device::new(&cell.addr).start(),
    );
    create_account(&ana.core, "Ana").await;
    create_account(&ben.core, "Ben").await;
    let (chat, _) = connect(&ana, &ben).await;
    let text = spec();
    assert!(matches!(long_form_view(&text), LongFormView::Ok { .. }));
    let revision = stored(&ana.core, &chat, &text).await;
    assert_eq!(
        ana.core.send_long_form(&chat, revision).await,
        SendLongForm::MediaOff
    );
    assert!(
        timeline(&ana.core, &chat)
            .await
            .iter()
            .all(|message| message.attachments.is_empty())
    );
}

#[tokio::test]
async fn forwarded_long_form_keeps_its_document() {
    let pair = Pair::start().await;
    let third = Device::new(&pair.cell.addr);
    let cy = third.start();
    create_account(&cy.core, "Cy").await;
    let (destination, cy_chat) = connect(&pair.ben, &cy).await;
    let core = &pair.ben.core;
    assert_eq!(core.set_network(Network::Wifi).await, SetNetwork::Ok);
    assert_eq!(cy.core.set_network(Network::Wifi).await, SetNetwork::Ok);
    let text = spec();
    let opening = excerpt(&text);
    let id = send(&pair.ana.core, &pair.from, &text).await;
    wait_attachment(core, &pair.to, &id, 0, AttachmentState::Cached).await;

    assert_eq!(
        core.forward_media(&pair.to, &id, std::slice::from_ref(&destination))
            .await,
        ForwardMedia::Queued { count: 1 }
    );
    let copy = eventually("Cy caches the forwarded long form", || async {
        timeline(&cy.core, &cy_chat)
            .await
            .into_iter()
            .find(|message| {
                message.state == MessageState::Received
                    && message
                        .attachments
                        .first()
                        .is_some_and(|part| part.state == AttachmentState::Cached)
            })
    })
    .await;
    assert!(copy.forwarded);
    assert_eq!(copy.text, opening);
    assert_eq!(copy.attachments[0].document, long_form(true));
    assert!(matches!(
        cy.core.document_open(&cy_chat, &copy.id, 0).await,
        DocumentOpen::Ok { .. }
    ));
}

#[tokio::test]
async fn expired_long_form_closes_the_reader() {
    let pair = Pair::start().await;
    let core = &pair.ben.core;
    assert_eq!(core.set_network(Network::Wifi).await, SetNetwork::Ok);
    let id = send(&pair.ana.core, &pair.from, &spec()).await;
    wait_attachment(core, &pair.to, &id, 0, AttachmentState::Cached).await;
    let DocumentPage::Ok { links, .. } = core.document_page(&pair.to, &id, 0, 0).await else {
        panic!("a page");
    };
    let link = links.first().expect("a link on the first page").clone();

    // Move only this message's deadline: the next read is refused at once,
    // before the expiry sweep runs.
    assert_eq!(
        local_db(&pair.receiver, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .execute(
                "UPDATE messages SET expires_at = 1 WHERE chat_id = ?1 AND id = ?2",
                (&pair.to, &id),
            )
            .unwrap(),
        1
    );
    assert!(matches!(
        core.document_open(&pair.to, &id, 0).await,
        DocumentOpen::NotFound
    ));
    assert!(matches!(
        core.document_page(&pair.to, &id, 0, 0).await,
        DocumentPage::NotFound
    ));
    assert!(core.document_copy_source(&pair.to, &id, 0).await.is_err());
    assert!(!matches!(
        core.chat_link(&link.target).await,
        ChatLink::Current { .. }
    ));
}

/// 258 pages in about 706 KB (the core unit test's fixture): under the
/// size bound, over the page cap.
fn page_cap_fixture() -> Vec<u8> {
    let mut text = String::new();
    for _ in 0..86 {
        text.push_str("A short line of prose.\n\n```\nabcde\n");
        text.push_str(&"c".repeat(8189));
        text.push_str("\n```\n\n");
    }
    text.into_bytes()
}

#[tokio::test]
async fn past_the_page_cap_open_and_copy_are_too_large() {
    let pair = Pair::start().await;
    let core = &pair.ana.core;
    let bytes = page_cap_fixture();
    let meta = MediaMeta {
        media_type: "text/markdown".into(),
        name: Some("pages.md".into()),
        size: bytes.len() as u64,
        width: None,
        height: None,
        duration_ms: None,
        waveform: None,
        thumbnail: None,
        alt: None,
    };
    let MediaBegin::Ok { transfer_id } = core.media_begin(&pair.from, meta, false).await else {
        panic!("media intake refused the document");
    };
    for (n, chunk) in bytes.chunks(64 * 1024).enumerate() {
        let put = core.put_chunk(&transfer_id, (n * 64 * 1024) as u64, chunk);
        assert!(matches!(put, PutChunk::Ok { .. }), "{put:?}");
    }
    assert_eq!(
        core.media_finish(&transfer_id).await,
        MediaFinish::Sealed {
            pages: None,
            protected: false
        }
    );
    let SendMedia::Queued { message } = core.send_media(&pair.from, &[transfer_id], "").await
    else {
        panic!("the document was not queued");
    };
    wait_attachment(core, &pair.from, &message.id, 0, AttachmentState::Cached).await;
    assert!(matches!(
        core.document_open(&pair.from, &message.id, 0).await,
        DocumentOpen::TooLarge
    ));
    assert!(matches!(
        core.document_copy_source(&pair.from, &message.id, 0).await,
        Err(DocumentCopy::TooLarge)
    ));
}
