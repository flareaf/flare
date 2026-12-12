//! Receiving, playing, saving and forwarding through the real media path
//! (docs/guidelines/delivery.md D11–D13; envelopes.md E2–E3; wireframes 9.3–9.8).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[cfg(feature = "progressive-video")]
#[path = "media_receive/fallback.rs"]
mod fallback;
#[path = "media_receive/fixture.rs"]
mod fixture;
#[path = "media_receive/forward.rs"]
mod forward;
#[path = "media_receive/long_form.rs"]
mod long_form;
#[path = "media_receive/pdf.rs"]
mod pdf;
#[cfg(feature = "progressive-video")]
#[path = "media_receive/playback.rs"]
mod playback;
#[cfg(feature = "progressive-video")]
#[path = "media_receive/progressive.rs"]
mod progressive;
#[path = "media_receive/receipts.rs"]
mod receipts;
#[path = "media_receive/storage.rs"]
mod storage;
mod support;
#[cfg(feature = "progressive-video")]
#[path = "media_receive/tamper.rs"]
mod tamper;

use flare_core::outcome::{
    AttachmentState, DownloadAttachment, DownloadPrefs, Event, MediaPrefs, MediaPrefsResult,
    Network, SetNetwork,
};

use fixture::{FILE, PHOTO, Pair, Part, VIDEO, WAVEFORM, payload, wait_attachment, wait_received};
use rusqlite::OpenFlags;
use support::eventually;

#[tokio::test]
async fn photo_downloads_by_itself_on_wifi() {
    let pair = Pair::start().await;
    let core = &pair.ben.core;
    assert_eq!(core.set_network(Network::Wifi).await, SetNetwork::Ok);
    let (id, photo) = pair.photo().await;

    let received = wait_attachment(core, &pair.to, &id, 0, AttachmentState::Cached).await;
    assert!(received.text.is_empty(), "media needs no caption");
    let source = core.media_source(&pair.to, &id, 0).await.unwrap();
    assert_eq!(source.media_type, PHOTO);
    assert_eq!(source.read_range(0, source.plain_len - 1).unwrap(), photo);
}

/// Background, then return on the same Wi-Fi: the reloaded session knows no
/// network, so nothing fetches until the app reports again, and the same
/// Wi-Fi it reported before the pause is applied anew.
#[tokio::test]
async fn a_resumed_session_waits_for_a_fresh_report_of_the_same_wifi() {
    let pair = Pair::start().await;
    let core = &pair.ben.core;
    core.pause().await;
    core.resume();
    let (id, photo) = pair.photo().await;
    let received = wait_received(core, &pair.to, &id).await;
    assert_eq!(received.attachments[0].state, AttachmentState::Remote);
    assert!(received.attachments[0].manual_download);
    assert_eq!(core.set_network(Network::Wifi).await, SetNetwork::Ok);
    wait_attachment(core, &pair.to, &id, 0, AttachmentState::Cached).await;
    let source = core.media_source(&pair.to, &id, 0).await.unwrap();
    assert_eq!(source.read_range(0, source.plain_len - 1).unwrap(), photo);
    // The views heard the policy's snapshot before the transfer it woke:
    // the last word on the photo is that it is cached.
    eventually("the last view of the photo is cached", || async {
        let events = pair.ben.events.lock().unwrap();
        (last_view(&events, &id) == Some(AttachmentState::Cached)).then_some(())
    })
    .await;
}

/// A reload forgets the network; the views hear which rows now wait for a
/// tap, so none keeps a spinner without its Download.
#[tokio::test]
async fn a_reload_announces_the_rows_it_stops() {
    let pair = Pair::start().await;
    let core = &pair.ben.core;
    assert_eq!(core.set_network(Network::Unknown).await, SetNetwork::Ok);
    let (id, _) = pair.photo().await;
    assert!(wait_received(core, &pair.to, &id).await.attachments[0].manual_download);
    core.pause().await;
    // As a Wi-Fi session left it: wanted, not yet fetched.
    fixture::local_db(&pair.receiver, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .execute(
            "UPDATE attachments SET wanted = 1 WHERE message_id = ?1",
            [&id],
        )
        .unwrap();
    pair.ben.events.lock().unwrap().clear();
    core.resume();
    eventually("the reload announces the photo waits for a tap", || async {
        fixture::timeline(core, &pair.to).await;
        let events = pair.ben.events.lock().unwrap();
        events
            .iter()
            .any(|event| match event {
                Event::MessagesChanged { messages, .. } => messages
                    .iter()
                    .any(|message| message.id == id && message.attachments[0].manual_download),
                _ => false,
            })
            .then_some(())
    })
    .await;
}

/// The state of the first attachment in the last view of `id` the views heard.
fn last_view(events: &[Event], id: &str) -> Option<AttachmentState> {
    events.iter().rev().find_map(|event| match event {
        Event::MessagesChanged { messages, .. } => messages
            .iter()
            .find(|message| message.id == id)
            .map(|message| message.attachments[0].state),
        _ => None,
    })
}

#[tokio::test]
async fn file_waits_on_cellular() {
    let pair = Pair::start().await;
    let core = &pair.ben.core;
    assert_eq!(core.set_network(Network::Cellular).await, SetNetwork::Ok);
    let file = payload(5 * 1024 * 1024);
    let photo = payload(24 * 1024);
    let video = payload(96 * 1024);
    let wifi_file = payload(10 * 1024);
    let id = pair
        .send(
            &[
                Part::named("file.bin", FILE, &file),
                Part::named("photo.jpg", PHOTO, &photo),
                Part::named("clip.mp4", VIDEO, &video),
                Part::named("notes.bin", FILE, &wifi_file),
            ],
            "Three kinds of attachment",
        )
        .await;

    // The later photo has finished, so the download worker has had a chance
    // to consider these earlier and later attachments from the same envelope.
    let received = wait_attachment(core, &pair.to, &id, 1, AttachmentState::Cached).await;
    assert_eq!(received.attachments[0].state, AttachmentState::Remote);
    assert_eq!(received.attachments[2].state, AttachmentState::Remote);
    assert!(core.media_source(&pair.to, &id, 0).await.is_none());

    assert_eq!(
        core.download_attachment(&pair.to, &id, 0).await,
        DownloadAttachment::Queued
    );
    wait_attachment(core, &pair.to, &id, 0, AttachmentState::Cached).await;
    let source = core.media_source(&pair.to, &id, 0).await.unwrap();
    assert_eq!(source.read_range(0, source.plain_len - 1).unwrap(), file);

    assert_eq!(core.set_network(Network::Wifi).await, SetNetwork::Ok);
    let wifi = wait_attachment(core, &pair.to, &id, 3, AttachmentState::Cached).await;
    assert_eq!(wifi.attachments[2].state, AttachmentState::Remote);
    assert_eq!(
        core.download_attachment(&pair.to, &id, 2).await,
        DownloadAttachment::Queued,
        "even on Wi-Fi the video waits for its own tap"
    );
    // Recomputing automatic wants must not cancel an explicit tap.
    assert_eq!(core.set_network(Network::Cellular).await, SetNetwork::Ok);
    wait_attachment(core, &pair.to, &id, 2, AttachmentState::Cached).await;
    let source = core.media_source(&pair.to, &id, 2).await.unwrap();
    assert_eq!(source.read_range(0, source.plain_len - 1).unwrap(), video);
}

#[tokio::test]
async fn voice_respects_network_without_autoplay() {
    let pair = Pair::start().await;
    let core = &pair.ben.core;
    let MediaPrefsResult::Ok { prefs } = core.media_prefs().await else {
        panic!("Ben's media preferences are readable");
    };
    assert!(
        prefs.wifi.voice && prefs.cellular.voice,
        "voice keeps its default"
    );
    assert!(
        !prefs.autoplay_gif && !prefs.autoplay_video,
        "autoplay starts off"
    );
    // Voice off on cellular. Turning both autoplay choices on fetches nothing.
    let rules = MediaPrefs {
        cellular: DownloadPrefs {
            voice: false,
            ..prefs.cellular
        },
        autoplay_gif: true,
        autoplay_video: true,
        ..prefs
    };
    assert_eq!(
        core.set_media_prefs(rules).await,
        MediaPrefsResult::Ok { prefs: rules }
    );
    assert_eq!(
        core.media_prefs().await,
        MediaPrefsResult::Ok { prefs: rules }
    );
    assert_eq!(core.set_network(Network::Cellular).await, SetNetwork::Ok);
    let audio = payload(23 * 1024);
    let clip = payload(64 * 1024);
    let photo = payload(24 * 1024);
    let voice = |name: &'static str| Part {
        voice: true,
        ..Part::named(name, "audio/ogg", &audio)
    };
    let cellular = pair
        .send(
            &[
                voice("cellular.ogg"),
                Part::named("clip.mp4", VIDEO, &clip),
                Part::named("photo.jpg", PHOTO, &photo),
            ],
            "",
        )
        .await;
    // The later photo settled, so the worker considered the earlier parts.
    let received = wait_attachment(core, &pair.to, &cellular, 2, AttachmentState::Cached).await;
    assert_eq!(received.attachments[0].waveform.as_deref(), Some(WAVEFORM));
    for index in [0, 1] {
        let part = &received.attachments[index];
        assert_eq!(part.state, AttachmentState::Remote);
        assert!(part.manual_download, "only a tap fetches part {index}");
        assert!(
            core.media_source(&pair.to, &cellular, index as u32)
                .await
                .is_none()
        );
    }

    // An unknown network fetches nothing by itself, though voice is on there.
    assert_eq!(core.set_network(Network::Unknown).await, SetNetwork::Ok);
    let unknown = pair.send(&[voice("unknown.ogg")], "").await;
    let received = wait_received(core, &pair.to, &unknown).await;
    assert_eq!(received.attachments[0].state, AttachmentState::Remote);
    assert!(received.attachments[0].manual_download);

    // Wi-Fi fetches both voice notes; the video waits for its own tap.
    assert_eq!(core.set_network(Network::Wifi).await, SetNetwork::Ok);
    for id in [&unknown, &cellular] {
        wait_attachment(core, &pair.to, id, 0, AttachmentState::Cached).await;
        let source = core.media_source(&pair.to, id, 0).await.unwrap();
        assert_eq!(source.read_range(0, source.plain_len - 1).unwrap(), audio);
    }
    let received = wait_attachment(core, &pair.to, &cellular, 0, AttachmentState::Cached).await;
    assert_eq!(received.attachments[1].state, AttachmentState::Remote);

    // Back on cellular, a disabled voice note is still one tap away.
    assert_eq!(core.set_network(Network::Cellular).await, SetNetwork::Ok);
    let tapped = pair.send(&[voice("tapped.ogg")], "").await;
    let received = wait_received(core, &pair.to, &tapped).await;
    assert!(received.attachments[0].manual_download);
    assert_eq!(
        core.download_attachment(&pair.to, &tapped, 0).await,
        DownloadAttachment::Queued
    );
    let received = wait_attachment(core, &pair.to, &tapped, 0, AttachmentState::Cached).await;
    assert!(!received.attachments[0].manual_download);
    // Turning autoplay off again changes no cache state.
    let quiet = MediaPrefs {
        autoplay_gif: false,
        autoplay_video: false,
        ..rules
    };
    assert_eq!(
        core.set_media_prefs(quiet).await,
        MediaPrefsResult::Ok { prefs: quiet }
    );
    let received = wait_received(core, &pair.to, &cellular).await;
    assert_eq!(received.attachments[0].state, AttachmentState::Cached);
    assert_eq!(received.attachments[1].state, AttachmentState::Remote);
}

#[tokio::test]
async fn range_across_chunk_boundary() {
    let pair = Pair::start().await;
    let (id, photo) = pair.photo().await;
    let core = &pair.ben.core;
    wait_attachment(core, &pair.to, &id, 0, AttachmentState::Cached).await;
    let source = core.media_source(&pair.to, &id, 0).await.unwrap();
    // The eight-byte length prefix puts byte 65,528 in the second chunk.
    assert_eq!(
        source.read_range(65_520, 65_560).unwrap(),
        photo[65_520..=65_560]
    );
    assert_eq!(
        source.read_range(196_599, 196_608).unwrap(),
        photo[196_599..=196_608]
    );
}

#[tokio::test]
async fn last_byte_range() {
    let pair = Pair::start().await;
    let (id, photo) = pair.photo().await;
    let core = &pair.ben.core;
    wait_attachment(core, &pair.to, &id, 0, AttachmentState::Cached).await;
    let source = core.media_source(&pair.to, &id, 0).await.unwrap();
    let last = photo.len() - 1;
    assert_eq!(
        source.read_range(last as u64, last as u64).unwrap(),
        [photo[last]]
    );
    assert!(source.read_range(last as u64, last as u64 + 1).is_err());
}

#[tokio::test]
async fn download_emits_messages_changed() {
    let pair = Pair::start().await;
    let (id, _) = pair.photo().await;
    eventually("Ben's listener receives the cached attachment", || async {
        let events = pair.ben.events.lock().unwrap();
        events
            .iter()
            .any(|event| {
                matches!(event, Event::MessagesChanged { chat_id, messages } if chat_id == &pair.to
                    && messages.iter().any(|message| message.id == id
                        && message.attachments.first().is_some_and(|part| part.state == AttachmentState::Cached)))
            })
            .then_some(())
    })
    .await;
}
