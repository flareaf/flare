//! Real-cell media index and local storage (wireframes 9.6, 9.8; app.md F5, E2).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use flare_core::Core;
use flare_core::MediaMeta;
use flare_core::outcome::{
    AttachmentState, ChatLink, ChatMedia, ClearMedia, DownloadAttachment, DownloadPrefs, Edit,
    MediaBegin, MediaFinish, MediaPrefs, MediaPrefsResult, MediaTab, Messages, PutChunk, Retract,
    Send, SendMedia, ServerInfo, StorageUsage,
};
use support::people::{connect, make_account, send};
use support::{Cell, eventually};

async fn stage(core: &Core, chat: &str, name: String, kind: &str) -> String {
    let bytes = b"some synthetic bytes";
    // Each picture is described by its own name, so a misplaced one shows.
    let alt = kind
        .starts_with("image/")
        .then(|| format!("Described {name}"));
    let meta = MediaMeta {
        name: Some(name),
        media_type: kind.into(),
        size: bytes.len() as u64,
        width: None,
        height: None,
        duration_ms: None,
        waveform: None,
        thumbnail: None,
        alt,
    };
    let MediaBegin::Ok { transfer_id } = core.media_begin(chat, meta, false).await else {
        panic!("media intake")
    };
    assert_eq!(
        core.put_chunk(&transfer_id, 0, bytes),
        PutChunk::Ok {
            received: bytes.len() as u64
        }
    );
    assert_eq!(
        core.media_finish(&transfer_id).await,
        MediaFinish::Sealed {
            pages: None,
            protected: false
        }
    );
    transfer_id
}

async fn send_files(core: &Core, chat: &str, prefix: &str, kind: &str, n: usize) -> String {
    let mut ids = Vec::with_capacity(n);
    for index in 0..n {
        ids.push(stage(core, chat, format!("{prefix}-{index}"), kind).await);
    }
    let SendMedia::Queued { message } = core.send_media(chat, &ids, "").await else {
        panic!("media is queued")
    };
    message.id
}

async fn configure(a: &Core, b: &Core) {
    for core in [a, b] {
        assert!(matches!(
            core.server_info().await,
            ServerInfo::Known { media: true, .. }
        ));
    }
    let none = DownloadPrefs {
        photo: false,
        voice: false,
        video: false,
        file: false,
    };
    // Video autoplay on: a playback choice never fetches a byte.
    let prefs = MediaPrefs {
        wifi: none,
        cellular: none,
        keep_days: 0,
        autoplay_gif: false,
        autoplay_video: true,
    };
    assert_eq!(
        b.set_media_prefs(prefs).await,
        MediaPrefsResult::Ok { prefs }
    );
    // A known network whose rules fetch nothing: every byte here is a tap.
    assert_eq!(
        b.set_network(flare_core::outcome::Network::Wifi).await,
        flare_core::outcome::SetNetwork::Ok
    );
}

async fn message_is(core: &Core, chat: &str, id: &str, state: AttachmentState) {
    eventually("attachment is in the requested state", || async {
        let Messages::Ok { messages, .. } = core.messages(chat, None, None).await else {
            return None;
        };
        messages
            .iter()
            .any(|m| m.id == id && m.attachments.first().is_some_and(|a| a.state == state))
            .then_some(())
    })
    .await;
}

#[tokio::test]
async fn the_index_pages_all_70_photos_and_separates_files_and_links() {
    let cell = Cell::start_with(&[("FLARE_MEDIA", "on"), ("FLARE_BLOB_MIN_FREE_BYTES", "1")]).await;
    let a = make_account(&cell, "Ana").await;
    let b = make_account(&cell, "Ben").await;
    let (ac, bc) = connect(&a, &b).await;
    configure(&a.core, &b.core).await;
    let mut all_ids = Vec::new();
    for i in 0..7 {
        all_ids.push(send_files(&a.core, &ac, &format!("coast-{i}"), "image/jpeg", 10).await);
    }
    let files = send_files(&a.core, &ac, "note", "text/plain", 2).await;
    send(
        &a.core,
        &ac,
        "See https://example.test/tides, then http://example.test/seat.",
    )
    .await;
    for id in all_ids.iter().chain(std::iter::once(&files)) {
        message_is(&b.core, &bc, id, AttachmentState::Remote).await;
    }
    let ChatMedia::Ok {
        items: first,
        next: Some(next),
        links,
    } = b.core.chat_media(&bc, MediaTab::Media, None).await
    else {
        panic!("first page names another page")
    };
    assert_eq!(first.len(), 60);
    assert!(links.is_empty());
    let ChatMedia::Ok {
        items: rest,
        next: None,
        ..
    } = b.core.chat_media(&bc, MediaTab::Media, Some(&next)).await
    else {
        panic!("second page exhausts the index")
    };
    assert_eq!(rest.len(), 10);
    let seen: std::collections::HashSet<_> = first
        .iter()
        .chain(&rest)
        .map(|item| (&item.message_id, item.attachment.index))
        .collect();
    assert_eq!(seen.len(), 70, "pages never repeat an attachment");
    for item in first.iter().chain(&rest) {
        let name = item.attachment.name.as_deref().unwrap();
        assert_eq!(
            item.attachment.alt.as_deref(),
            Some(format!("Described {name}").as_str()),
            "the gallery reads each picture's own description"
        );
    }
    let ChatMedia::Ok { items, .. } = b.core.chat_media(&bc, MediaTab::Files, None).await else {
        panic!("file index")
    };
    assert_eq!(items.len(), 2);
    assert!(items.iter().all(|item| item.message_id == files));
    assert!(items.iter().all(|item| item.attachment.alt.is_none()));
    let links = eventually(
        "both complete addresses appear without fetching them",
        || async {
            match b.core.chat_media(&bc, MediaTab::Links, None).await {
                ChatMedia::Ok { links, .. } if links.len() == 2 => Some(links),
                _ => None,
            }
        },
    )
    .await;
    assert_eq!(
        links
            .iter()
            .map(|link| link.target.destination.as_str())
            .collect::<Vec<_>>(),
        ["https://example.test/tides", "http://example.test/seat"]
    );
    assert!(matches!(
        b.core.chat_link(&links[0].target).await,
        ChatLink::Current { .. }
    ));
    let mut forged = links[0].target.clone();
    forged.destination = "https://elsewhere.test/".into();
    assert_eq!(b.core.chat_link(&forged).await, ChatLink::Stale);
}

async fn read_message(
    core: &Core,
    chat: &str,
    id: &str,
    test: impl Fn(&flare_core::outcome::Message) -> bool,
) -> flare_core::outcome::Message {
    eventually("the message reaches the reader", || async {
        let Messages::Ok { messages, .. } = core.messages(chat, None, None).await else {
            return None;
        };
        messages.into_iter().find(|m| m.id == id && test(m))
    })
    .await
}

#[tokio::test]
async fn text_links_authorize_without_media() {
    let cell = Cell::start_with(&[("FLARE_MEDIA", "off")]).await;
    let a = make_account(&cell, "Ana").await;
    let b = make_account(&cell, "Ben").await;
    let (ac, bc) = connect(&a, &b).await;
    assert!(matches!(
        b.core.server_info().await,
        ServerInfo::Known { media: false, .. }
    ));
    let text =
        "שלום 👋🏽 𝒳 see (https://first.example/a_(b)) and HTTPS://Second.Example/path?q=1#top.";
    let Send::Queued { message } = a.core.send(&ac, text.into()).await else {
        panic!("text is queued")
    };
    let received = read_message(&b.core, &bc, &message.id, |m| m.links.len() == 2).await;
    let second = &received.links[1];
    assert_eq!(second.target.occurrence, 1);
    assert_eq!(
        second.target.destination,
        "HTTPS://Second.Example/path?q=1#top"
    );
    assert_eq!(second.host, "second.example");
    let units: Vec<u16> = text.encode_utf16().collect();
    assert_eq!(
        String::from_utf16_lossy(&units[second.start as usize..second.end as usize]),
        second.target.destination
    );
    let ChatMedia::Ok { links, .. } = b.core.chat_media(&bc, MediaTab::Links, None).await else {
        panic!("links are listed with media off")
    };
    assert_eq!(
        links.iter().map(|link| &link.target).collect::<Vec<_>>(),
        received
            .links
            .iter()
            .map(|link| &link.target)
            .collect::<Vec<_>>()
    );
    for tab in [MediaTab::Media, MediaTab::Files] {
        assert_eq!(b.core.chat_media(&bc, tab, None).await, ChatMedia::MediaOff);
    }
    assert_eq!(
        b.core.chat_link(&second.target).await,
        ChatLink::Current {
            destination: "HTTPS://Second.Example/path?q=1#top".into(),
            open: "https://second.example/path?q=1#top".into(),
        }
    );

    // The same address kept at another place voids the inspected handle.
    let edited = "HTTPS://Second.Example/path?q=1#top first, then https://first.example/a_(b)";
    assert!(matches!(
        a.core.edit(&ac, &message.id, edited).await,
        Edit::Ok { .. }
    ));
    let changed = read_message(&b.core, &bc, &message.id, |m| m.text == edited).await;
    assert_eq!(b.core.chat_link(&second.target).await, ChatLink::Stale);
    let fresh = changed.links[0].target.clone();
    assert!(matches!(
        b.core.chat_link(&fresh).await,
        ChatLink::Current { .. }
    ));

    assert!(matches!(
        a.core.retract(&ac, std::slice::from_ref(&message.id)).await,
        Retract::Ok { .. }
    ));
    read_message(&b.core, &bc, &message.id, |m| m.retracted).await;
    assert_eq!(b.core.chat_link(&fresh).await, ChatLink::NotFound);
}

#[tokio::test]
async fn clearing_retires_this_copy_without_mutating_the_sender_or_auto_downloading_it_again() {
    let cell = Cell::start_with(&[
        ("FLARE_MEDIA", "on"),
        ("FLARE_BLOB_MIN_FREE_BYTES", "1"),
        ("FLARE_BLOB_RETENTION", "keep"),
    ])
    .await;
    let a = make_account(&cell, "Ana").await;
    let b = make_account(&cell, "Ben").await;
    let (ac, bc) = connect(&a, &b).await;
    configure(&a.core, &b.core).await;
    let id = send_files(&a.core, &ac, "clear-me", "image/jpeg", 1).await;
    message_is(&b.core, &bc, &id, AttachmentState::Remote).await;
    assert_eq!(
        b.core.download_attachment(&bc, &id, 0).await,
        DownloadAttachment::Queued
    );
    message_is(&b.core, &bc, &id, AttachmentState::Cached).await;
    let StorageUsage::Ok { visual, chats, .. } = b.core.storage_usage().await else {
        panic!("cache counted")
    };
    assert!(visual > 0);
    assert_eq!(chats[0].total, visual);
    assert_eq!(
        b.core.clear_chat_media(&bc).await,
        ClearMedia::Cleared { bytes: visual }
    );
    let StorageUsage::Ok {
        total,
        store,
        chats,
        ..
    } = b.core.storage_usage().await
    else {
        panic!("usage after clear")
    };
    assert_eq!(total, store);
    assert!(chats.is_empty());
    assert!(
        a.core.media_source(&ac, &id, 0).await.is_some(),
        "sender keeps its cached copy"
    );
    let MediaPrefsResult::Ok { mut prefs } = b.core.media_prefs().await else {
        panic!("preferences")
    };
    prefs.wifi.photo = true;
    assert_eq!(
        b.core.set_media_prefs(prefs).await,
        MediaPrefsResult::Ok { prefs }
    );
    let ChatMedia::Ok { items, .. } = b.core.chat_media(&bc, MediaTab::Media, None).await else {
        panic!("index after clear")
    };
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].message_id, id);
    assert!(items[0].attachment.manual_download);
    assert_eq!(
        b.core.download_attachment(&bc, &id, 0).await,
        DownloadAttachment::Queued
    );
    message_is(&b.core, &bc, &id, AttachmentState::Cached).await;
}
