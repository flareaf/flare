//! A PDF's page count and cover reach its reader before the file does,
//! the reader's commands read it only once core has checked it, a link
//! annotation opens only after native re-verification, and a forward keeps
//! the count and cover under fresh keys (docs/guidelines/envelopes.md E2,
//! E10; docs/guidelines/text.md T4, T6; docs/guidelines/app.md F2).

// The forward tests' pairing helper, loaded here too: it is private there.
#[allow(clippy::duplicate_mod)]
#[path = "agent.rs"]
mod agent;

use flare_core::outcome::{
    AttachmentState, ChatLink, Contacts, CreateGroup, DocumentFind, DocumentKind, DocumentLocus,
    DocumentOpen, DocumentPage, DocumentView, ForwardMedia, GroupInfoResult, LinkArea, MediaBegin,
    MediaCover, MediaFinish, MessageState, Network, PutChunk, Roles, SendMedia, SetNetwork,
    SetPrivacy,
};
use flare_core::{Core, MediaMeta};

use super::fixture::{Pair, timeline, wait_attachment};
use crate::support::pdf::{annotated, encrypted, pages, uri};
use crate::support::people::{connect, create_account};
use crate::support::{Device, eventually};

const PDF: &str = "application/pdf";

fn cover() -> String {
    "AbC-_9".repeat(40)
}

/// Sends `bytes` as one PDF, with `cover` when core takes one.
async fn send_pdf(
    core: &Core,
    chat: &str,
    name: &str,
    bytes: &[u8],
    cover: Option<&str>,
) -> String {
    let meta = MediaMeta {
        name: Some(name.into()),
        media_type: PDF.into(),
        size: bytes.len() as u64,
        width: None,
        height: None,
        duration_ms: None,
        waveform: None,
        thumbnail: None,
        alt: None,
    };
    let MediaBegin::Ok { transfer_id } = core.media_begin(chat, meta, false).await else {
        panic!("a PDF intake starts");
    };
    let mut offset = 0;
    for chunk in bytes.chunks(256 * 1024) {
        let received = offset + chunk.len() as u64;
        assert_eq!(
            core.put_chunk(&transfer_id, offset, chunk),
            PutChunk::Ok { received }
        );
        offset = received;
    }
    assert!(matches!(
        core.media_finish(&transfer_id).await,
        MediaFinish::Sealed { .. }
    ));
    if let Some(cover) = cover {
        assert_eq!(core.media_cover(&transfer_id, cover.into()), MediaCover::Ok);
    }
    let SendMedia::Queued { message } = core.send_media(chat, &[transfer_id], "").await else {
        panic!("the PDF is queued");
    };
    message.id
}

fn pdf_view(pages: Option<u32>, cover: Option<String>) -> Option<DocumentView> {
    Some(DocumentView {
        kind: DocumentKind::Pdf,
        long_form: false,
        pages,
        cover,
    })
}

#[tokio::test]
async fn pdf_pages_and_cover_round_trip() {
    let pair = Pair::start().await;
    let id = send_pdf(
        &pair.ana.core,
        &pair.from,
        "Plan.pdf",
        &pages(30),
        Some(&cover()),
    )
    .await;
    let core = &pair.ben.core;
    let received = wait_attachment(core, &pair.to, &id, 0, AttachmentState::Cached).await;
    assert_eq!(
        received.attachments[0].document,
        pdf_view(Some(30), Some(cover()))
    );
    let DocumentOpen::Ok {
        kind,
        title,
        pages: count,
        outline,
        ..
    } = core.document_open(&pair.to, &id, 0).await
    else {
        panic!("a cached PDF opens");
    };
    assert_eq!(
        (kind, title.as_str(), count),
        (DocumentKind::Pdf, "Plan", 30)
    );
    assert!(outline.is_empty());
    let DocumentPage::Ok { text, links, .. } = core.document_page(&pair.to, &id, 0, 29).await
    else {
        panic!("a PDF page answers its links");
    };
    assert!(text.is_empty() && links.is_empty());
    assert_eq!(
        core.document_page(&pair.to, &id, 0, 30).await,
        DocumentPage::NotFound
    );
    // Find and copy run in the reader over PDF.js's text, never here.
    assert_eq!(
        core.document_find(&pair.to, &id, 0, "page").await,
        DocumentFind::Unreadable
    );
    let sent = timeline(&pair.ana.core, &pair.from).await;
    let mine = sent.iter().find(|message| message.id == id).unwrap();
    assert_eq!(
        mine.attachments[0].document,
        pdf_view(Some(30), Some(cover()))
    );
}

#[tokio::test]
async fn pdf_open_statuses() {
    let pair = Pair::start().await;
    let core = &pair.ben.core;
    let cases = [
        (encrypted(2), DocumentOpen::Protected, Some(2)),
        (
            b"%PDF-1.7\nnot really".to_vec(),
            DocumentOpen::Unreadable,
            None,
        ),
        (pages(2001), DocumentOpen::TooLarge, None),
    ];
    for (bytes, status, counted) in cases {
        let id = send_pdf(&pair.ana.core, &pair.from, "Case.pdf", &bytes, None).await;
        let received = wait_attachment(core, &pair.to, &id, 0, AttachmentState::Cached).await;
        assert_eq!(received.attachments[0].document, pdf_view(counted, None));
        assert_eq!(core.document_open(&pair.to, &id, 0).await, status);
    }
    // Not here yet: the reader downloads it first.
    assert_eq!(core.set_network(Network::Cellular).await, SetNetwork::Ok);
    let id = send_pdf(&pair.ana.core, &pair.from, "Later.pdf", &pages(2), None).await;
    wait_attachment(core, &pair.to, &id, 0, AttachmentState::Remote).await;
    assert_eq!(
        core.document_open(&pair.to, &id, 0).await,
        DocumentOpen::NotCached
    );
}

#[tokio::test]
async fn pdf_links_open_only_after_native_checks() {
    let pair = Pair::start().await;
    let file = annotated(&[
        &uri("https://example.com/a"),
        "/Subtype /Link /A << /S /Launch /F (https://example.org/b?c=d) >>",
        &uri("javascript:alert(1)"),
        &uri("http://example.org/b?c=d"),
    ]);
    let id = send_pdf(&pair.ana.core, &pair.from, "Links.pdf", &file, None).await;
    let core = &pair.ben.core;
    wait_attachment(core, &pair.to, &id, 0, AttachmentState::Cached).await;
    let DocumentPage::Ok { links, .. } = core.document_page(&pair.to, &id, 0, 0).await else {
        panic!("the page answers its links");
    };
    let found: Vec<_> = links
        .iter()
        .map(|link| {
            (
                link.target.document.and_then(|locus| locus.annotation),
                link.target.destination.as_str(),
                link.host.as_str(),
                link.area.as_ref().map(|area| area.id.as_str()),
            )
        })
        .collect();
    // Each link names its own /URI annotation, never the Launch beside it.
    assert_eq!(
        found,
        [
            (Some(0), "https://example.com/a", "example.com", Some("10R")),
            (
                Some(3),
                "http://example.org/b?c=d",
                "example.org",
                Some("13R")
            )
        ]
    );
    assert_eq!(links[0].area, Some(LinkArea { id: "10R".into() }));
    let target = &links[0].target;
    let at = |annotation| {
        let mut moved = target.clone();
        moved.document = Some(DocumentLocus {
            index: 0,
            page: 0,
            annotation,
        });
        moved
    };
    assert_eq!(
        core.chat_link(target).await,
        ChatLink::Current {
            destination: "https://example.com/a".into(),
            open: "https://example.com/a".into(),
        }
    );
    let mut stale = target.clone();
    stale.revision = "0000000000000000".into();
    assert_eq!(core.chat_link(&stale).await, ChatLink::Stale);
    // Another annotation, a Launch action, or none at all never opens.
    for annotation in [Some(3), Some(1), Some(9), None] {
        assert_eq!(core.chat_link(&at(annotation)).await, ChatLink::Stale);
    }
    let mut launch = at(Some(1));
    launch.destination = "https://example.org/b?c=d".into();
    assert_eq!(core.chat_link(&launch).await, ChatLink::Stale);
    // Another scheme, even at its own place, never opens.
    let mut script = at(Some(2));
    script.destination = "javascript:alert(1)".into();
    assert_eq!(core.chat_link(&script).await, ChatLink::Stale);
    let mut gone = target.clone();
    gone.message_id = "no-such-message".into();
    assert_eq!(core.chat_link(&gone).await, ChatLink::NotFound);
    // An agent host is never handed a person's links.
    let host = agent_host(&pair).await;
    assert_eq!(host.core.chat_link(target).await, ChatLink::Denied);
}

/// An agent host Ana sponsors into a group she shares with Ben.
async fn agent_host(pair: &Pair) -> crate::support::Running {
    let ana = &pair.ana.core;
    let ben = eventually("Ana can add Ben to groups", || async {
        let Contacts::Ok { contacts } = ana.contacts().await else {
            return None;
        };
        contacts
            .into_iter()
            .find(|contact| contact.reachable && contact.name.as_deref() == Some("Ben"))
            .map(|contact| contact.id)
    })
    .await;
    assert_eq!(
        ana.set_privacy("new_group_agents", "allow").await,
        SetPrivacy::Ok
    );
    let CreateGroup::Started { chat_id } = ana.create_group("With software", &[ben], false).await
    else {
        panic!("Ana creates the group");
    };
    eventually("the group is installed", || async {
        matches!(ana.group_info(&chat_id).await, GroupInfoResult::Ok { .. }).then_some(())
    })
    .await;
    let read = Roles {
        read: true,
        ..Roles::default()
    };
    agent::admit(&pair.cell.addr, ana, &chat_id, read).await.0
}

#[tokio::test]
async fn pdf_forward_keeps_pages_and_cover() {
    let pair = Pair::start().await;
    let third = Device::new(&pair.cell.addr);
    let cy = third.start();
    create_account(&cy.core, "Cy").await;
    assert_eq!(cy.core.set_network(Network::Wifi).await, SetNetwork::Ok);
    let (destination, cy_chat) = connect(&pair.ben, &cy).await;
    let id = send_pdf(
        &pair.ana.core,
        &pair.from,
        "Plan.pdf",
        &pages(3),
        Some(&cover()),
    )
    .await;
    let core = &pair.ben.core;
    wait_attachment(core, &pair.to, &id, 0, AttachmentState::Cached).await;
    assert_eq!(
        core.forward_media(&pair.to, &id, std::slice::from_ref(&destination))
            .await,
        ForwardMedia::Queued { count: 1 }
    );
    let copy = eventually("Cy receives and caches the forwarded PDF", || async {
        timeline(&cy.core, &cy_chat)
            .await
            .into_iter()
            .find(|message| {
                message.state == MessageState::Received
                    && message.forwarded
                    && message
                        .attachments
                        .first()
                        .is_some_and(|part| part.state == AttachmentState::Cached)
            })
    })
    .await;
    assert_eq!(
        copy.attachments[0].document,
        pdf_view(Some(3), Some(cover()))
    );
    assert!(matches!(
        cy.core.document_open(&cy_chat, &copy.id, 0).await,
        DocumentOpen::Ok { pages: 3, .. }
    ));
}
