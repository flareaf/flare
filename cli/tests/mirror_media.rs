//! A fresh mirror keeps media whole: on a cell that stores media, a photo
//! and a video a friend sends after `flare mirror run` starts are
//! downloaded into the mirror's own directory without a tap
//! (docs/guidelines/mirror.md M1; docs/guidelines/delivery.md D11).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "mirror/fixture.rs"]
#[allow(dead_code)]
mod fixture;
#[path = "mirror/running.rs"]
#[allow(dead_code)]
mod running;
mod support;

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use flare_core::outcome::{Accept, CreateKeys, MediaBegin, MediaFinish, Publish, SendMedia};
use flare_core::secrets::MemorySecrets;
use flare_core::{CellAddr, Core, MediaMeta, Settings};

use fixture::{STEP, Window, phone, send_history, start_mirror, status_until};
use support::{Cell, Terminal};

/// The friend, as an app's core: the CLI sends no media.
async fn friend(cell: &Cell, data: &Path, phone: &Terminal) -> (Core, String) {
    let (_, port) = cell.url.rsplit_once(':').unwrap();
    let host = format!("localhost:{port}");
    let settings = Settings {
        data_dir: data.to_path_buf(),
        cell: CellAddr {
            host: host.clone(),
            base: cell.url.clone(),
        },
        server: host,
    };
    let core = Core::new(settings, Arc::<MemorySecrets>::default(), Box::new(|_| {}));
    assert_eq!(core.create_keys("Fen").await, CreateKeys::Created);
    assert!(matches!(core.publish().await, Publish::Ready { .. }));
    let invite = phone.one(&["invite"]);
    let Accept::Started { chat_id } = core.accept(invite["link"].as_str().unwrap()).await else {
        panic!("the friend could not accept the phone's invite");
    };
    (core, chat_id)
}

async fn send(core: &Core, chat: &str, media_type: &str, bytes: &[u8]) {
    core.server_info().await;
    let meta = MediaMeta {
        name: None,
        media_type: media_type.into(),
        size: bytes.len() as u64,
        width: None,
        height: None,
        duration_ms: None,
        waveform: None,
        thumbnail: None,
        alt: None,
    };
    let MediaBegin::Ok { transfer_id } = core.media_begin(chat, meta, false).await else {
        panic!("media intake did not start");
    };
    core.put_chunk(&transfer_id, 0, bytes);
    let finished = core.media_finish(&transfer_id).await;
    assert!(
        matches!(finished, MediaFinish::Sealed { .. }),
        "{finished:?}"
    );
    let sent = core.send_media(chat, &[transfer_id], "").await;
    assert!(matches!(sent, SendMedia::Queued { .. }), "{sent:?}");
}

/// The downloaded files in the mirror's media cache.
fn cached(dir: &Path) -> usize {
    std::fs::read_dir(dir.join("media")).map_or(0, |entries| {
        entries
            .filter_map(Result::ok)
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "sealed"))
            .count()
    })
}

#[tokio::test]
async fn a_fresh_mirror_downloads_a_photo_and_a_video_sent_after_it_starts() {
    let cell = Cell::start_with(&[
        ("FLARE_MEDIA", "on"),
        ("FLARE_BLOB_MIN_FREE_BYTES", "1"),
        ("FLARE_BLOB_RETENTION", "keep"),
    ]);
    let phone = phone(&cell);
    // Linked with an ordinary first run, so `mirror run` below is the
    // first to set this device's downloads.
    let mirror = Window::mirror(&cell, "mirror").finish(&phone, &["listen"]);
    send_history(&phone, &mirror.id);
    let data = tempfile::tempdir().unwrap();
    let (core, chat) = friend(&cell, data.path(), &phone).await;
    let online = core.clone();
    let run = tokio::spawn(async move { online.run().await });

    // As a new directory starts: core has not yet heard what the cell offers.
    let _ = std::fs::remove_file(mirror.terminal.dir.path().join("cell-capabilities.json"));
    let mut running = start_mirror(&mirror.terminal);
    status_until(mirror.terminal.dir.path(), "online", |status| {
        status["state"] == "online"
    });
    send(&core, &chat, "image/png", b"photo bytes for the mirror").await;
    send(&core, &chat, "video/mp4", b"video bytes for the mirror").await;

    let deadline = Instant::now() + STEP * 2;
    while cached(mirror.terminal.dir.path()) < 2 {
        assert!(
            Instant::now() < deadline,
            "the mirror never downloaded the photo and the video"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    running.terminate();
    assert_eq!(running.exit("mirror run after SIGTERM", STEP), 0);
    run.abort();
}
