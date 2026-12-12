//! Sending attachments through the real relay (docs/guidelines/delivery.md
//! D11–D13; envelopes.md E2–E3; app.md F2, F6; wireframe 9.3).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "media_send/fixture.rs"]
mod fixture;
#[path = "media_send/pdf.rs"]
mod pdf;
#[path = "media_send/restart.rs"]
mod restart;
mod support;

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use flare_core::blob::padme::sealed_len;
use flare_core::outcome::{
    AttachmentState, AttachmentView, CancelMedia, Event, MediaBegin, MediaFinish, MessageState,
    PutChunk, SendMedia,
};
use serde_json::json;

use fixture::{
    CHUNK, FILE_BYTES, HeldPiece, MIB, MIME, NAME, Pair, begin, changed, lost_piece, message, meta,
    payload, progress, put,
};
use support::eventually;
use support::people::{has_message, send};

#[tokio::test]
async fn a_file_crosses_the_cell_as_one_media_message() {
    let pair = Pair::on(true).await;
    assert_eq!(
        pair.peer
            .core
            .set_network(flare_core::outcome::Network::Cellular)
            .await,
        flare_core::outcome::SetNetwork::Ok,
    );
    let running = pair.sender.start();
    let bytes = payload(FILE_BYTES);
    let transfer = pair.stage(&running.core, &bytes).await;
    let ciphertext = fs::read(pair.staged(&transfer)).unwrap();
    let total = sealed_len(bytes.len() as u64);
    assert_eq!(ciphertext.len() as u64, total);
    assert_ne!(ciphertext.get(..64), bytes.get(..64));
    let held = HeldPiece::after(&pair.proxy, 0);
    let posts = pair.posts();
    let queued = pair
        .queue(&running.core, std::slice::from_ref(&transfer), "A file")
        .await;
    assert_view(&queued.attachments, Some(&transfer), "uploading");
    held.arrived().await;
    assert_eq!(pair.posts(), posts, "no envelope before the blob finishes");
    assert!(
        message(&pair.peer.core, &pair.peer_chat, &queued.id)
            .await
            .is_none()
    );

    held.release();
    let received = pair.received(&queued.id).await;
    assert_eq!(received.text, "A file");
    assert!(!received.mine);
    // Files wait on cellular, and the view says only a tap fetches this one.
    assert_view(&received.attachments, None, "remote");
    assert!(received.attachments[0].manual_download);
    let sent = pair.sent(&running.core, &queued.id).await;
    assert_view(&sent.attachments, Some(&transfer), "cached");
    assert_eq!(pair.posts(), posts + 1);
    pair.assert_relayed(&received.id, &ciphertext);
    assert_eq!(
        progress(&running.events, &transfer),
        [(0, total), (total, total)]
    );
}

#[tokio::test]
async fn out_of_order_chunk_is_refused() {
    let pair = Pair::on(true).await;
    let (core, _) = pair.sender.open();
    let bytes = payload(FILE_BYTES);
    let transfer = begin(&core, &pair.chat, bytes.len() as u64).await;
    let (first, rest) = bytes.split_at(CHUNK);
    assert_eq!(
        core.put_chunk(&transfer, CHUNK as u64, rest),
        PutChunk::Offset { expected: 0 }
    );
    let next = put(&core, &transfer, 0, first);
    assert_eq!(
        core.put_chunk(&transfer, 0, first),
        PutChunk::Offset { expected: next }
    );
    assert_eq!(core.media_finish(&transfer).await, MediaFinish::Short);
    put(&core, &transfer, next, rest);
    assert_eq!(
        core.media_finish(&transfer).await,
        MediaFinish::Sealed {
            pages: None,
            protected: false
        }
    );
}

#[tokio::test]
async fn abandoning_partially_written_or_sealed_intake_erases_ciphertext() {
    let pair = Pair::on(true).await;
    let (core, _) = pair.sender.open();
    let bytes = payload(FILE_BYTES);
    let partial = begin(&core, &pair.chat, bytes.len() as u64).await;
    put(&core, &partial, 0, &bytes[..CHUNK]);
    let sealed = pair.stage(&core, &bytes).await;
    for id in [partial, sealed] {
        assert!(pair.staged(&id).is_file());
        assert_eq!(core.cancel_intake(&id), CancelMedia::Cancelled);
        assert!(!pair.staged(&id).exists());
        assert_eq!(core.media_finish(&id).await, MediaFinish::Unknown);
        assert_eq!(
            core.send_media(&pair.chat, std::slice::from_ref(&id), "")
                .await,
            SendMedia::Unknown
        );
    }
}

#[tokio::test]
async fn too_large_is_refused_before_upload() {
    let pair = Pair::on(true).await;
    let (core, _) = pair.sender.open();
    let limit = 100 * MIB as u64;
    let (mut accepted, mut refused) = (0, limit);
    // Find two adjacent plaintext lengths on opposite sides of the sealed cap
    // without ever allocating either size.
    while refused - accepted > 1 {
        let middle = accepted + (refused - accepted) / 2;
        if sealed_len(middle) <= limit {
            accepted = middle;
        } else {
            refused = middle;
        }
    }
    assert!(refused < limit && sealed_len(refused) > limit);
    assert_eq!(
        core.media_begin(&pair.chat, meta(refused), false).await,
        MediaBegin::TooLarge
    );
    assert_staging_empty(&pair);
    assert!(pair.upload_trace().is_empty());
    assert_eq!(sealed_len(accepted), limit);
    begin(&core, &pair.chat, accepted).await;
}

#[tokio::test]
async fn media_off_cell_refuses() {
    let pair = Pair::on(false).await;
    let (core, _) = pair.sender.open();
    assert_eq!(
        core.media_begin(&pair.chat, meta(FILE_BYTES as u64), false)
            .await,
        MediaBegin::MediaOff
    );
    assert_eq!(
        core.send_media(&pair.chat, &["opaque-transfer".into()], "Disabled")
            .await,
        SendMedia::MediaOff
    );
    assert_staging_empty(&pair);
    assert!(pair.upload_trace().is_empty());
}

#[tokio::test]
async fn cancel_removes_message_and_staging() {
    let pair = Pair::on(true).await;
    let running = pair.sender.start();
    let transfer = pair.stage(&running.core, &payload(FILE_BYTES)).await;
    let staged = pair.staged(&transfer);
    let posts = pair.posts();
    let held = HeldPiece::after(&pair.proxy, 0);
    let queued = pair.queue(&running.core, &[transfer], "Do not send").await;
    held.arrived().await;
    assert!(staged.is_file());
    assert_eq!(
        running.core.cancel_media(&pair.chat, &queued.id).await,
        CancelMedia::Cancelled
    );
    assert!(!staged.exists());
    assert!(
        message(&running.core, &pair.chat, &queued.id)
            .await
            .is_none()
    );
    assert!(running.events.lock().unwrap().iter().any(|event| {
        matches!(event, Event::MessagesRemoved { chat_id, message_ids }
            if chat_id == &pair.chat && message_ids.as_slice() == std::slice::from_ref(&queued.id))
    }));

    // Even if the already-sent bytes finish on the server, cancellation wins.
    held.release();
    lost_piece(&pair).await;
    send(&running.core, &pair.chat, "Still here").await;
    has_message(
        &pair.peer.core,
        &pair.peer_chat,
        "Still here",
        MessageState::Received,
    )
    .await;
    assert!(
        message(&pair.peer.core, &pair.peer_chat, &queued.id)
            .await
            .is_none()
    );
    assert_eq!(pair.posts(), posts + 1, "only the later text was posted");
}

#[tokio::test]
async fn sent_state_emits_messages_changed() {
    let pair = Pair::on(true).await;
    let running = pair.sender.start();
    let first = pair.stage(&running.core, &payload(FILE_BYTES)).await;
    let second = pair.stage(&running.core, &payload(FILE_BYTES + 101)).await;
    let held = HeldPiece::after(&pair.proxy, 1);
    let posts = pair.posts();
    let queued = pair
        .queue(&running.core, &[first, second], "Two files")
        .await;
    assert_eq!(queued.attachments.len(), 2);
    assert!(
        queued
            .attachments
            .iter()
            .all(|file| file.state == AttachmentState::Uploading)
    );
    held.arrived().await;
    eventually(
        "one finished attachment redraws the bubble while the other uploads",
        || async {
            changed(&running.events, &pair.chat, &queued.id, |msg| {
                msg.state == MessageState::Sending
                    && msg
                        .attachments
                        .iter()
                        .any(|file| file.state == AttachmentState::Uploading)
                    && msg
                        .attachments
                        .iter()
                        .any(|file| file.state == AttachmentState::Sent)
            })
            .then_some(())
        },
    )
    .await;
    assert_eq!(
        pair.posts(),
        posts,
        "one complete blob cannot release the envelope"
    );
    held.release();
    let received = pair.received(&queued.id).await;
    let sizes: Vec<_> = received.attachments.iter().map(|file| file.size).collect();
    assert_eq!(sizes, [FILE_BYTES as u64, FILE_BYTES as u64 + 101]);
    eventually("the listener observes the sent bubble", || async {
        changed(&running.events, &pair.chat, &queued.id, |msg| {
            msg.state == MessageState::Sent
                && msg.attachments.len() == 2
                && msg
                    .attachments
                    .iter()
                    .all(|file| file.state == AttachmentState::Cached)
        })
        .then_some(())
    })
    .await;
}

#[tokio::test]
async fn only_ciphertext_on_disk() {
    let pair = Pair::on(true).await;
    let (core, _) = pair.sender.open();
    let bytes = payload(FILE_BYTES);
    let transfer = begin(&core, &pair.chat, bytes.len() as u64).await;
    assert!(pair.staged(&transfer).is_file());
    let dir = pair.sender.dir.path();
    let witness = &bytes[..64];
    assert_no_plaintext(dir, witness);
    let mut offset = 0;
    for chunk in bytes.chunks(CHUNK) {
        offset = put(&core, &transfer, offset, chunk);
        assert_no_plaintext(dir, witness);
    }
    assert_eq!(
        core.media_finish(&transfer).await,
        MediaFinish::Sealed {
            pages: None,
            protected: false
        }
    );
    assert_eq!(
        fs::metadata(pair.staged(&transfer)).unwrap().len(),
        sealed_len(bytes.len() as u64)
    );
    assert_no_plaintext(dir, witness);
}

fn assert_view(attachments: &[AttachmentView], transfer: Option<&str>, state: &str) {
    let [file] = attachments else {
        panic!("expected one attachment");
    };
    let mut view = serde_json::to_value(file).unwrap();
    // Whether a tap is needed is asserted where it matters.
    if let Some(fields) = view.as_object_mut() {
        fields.remove("manualDownload");
    }
    assert_eq!(
        view,
        json!({
            "index": 0,
            "mediaType": MIME,
            "name": NAME,
            "size": FILE_BYTES,
            "width": null,
            "height": null,
            "durationMs": null,
            "waveform": null,
            "thumbnail": null,
            "state": state,
            "transferId": transfer,
        })
    );
}

fn assert_staging_empty(pair: &Pair) {
    match fs::read_dir(pair.staging()) {
        Ok(mut entries) => assert!(entries.next().is_none(), "a refusal cannot stage a file"),
        Err(error) => assert_eq!(error.kind(), ErrorKind::NotFound),
    }
}

fn assert_no_plaintext(dir: &Path, witness: &[u8]) {
    for entry in dir.read_dir().unwrap() {
        let entry = entry.unwrap();
        let file_type = entry.file_type().unwrap();
        let path = entry.path();
        if file_type.is_dir() {
            assert_no_plaintext(&path, witness);
        } else if file_type.is_file() {
            let bytes = fs::read(&path).unwrap();
            assert!(
                !bytes.windows(witness.len()).any(|window| window == witness),
                "plaintext in {path:?}"
            );
        }
    }
}
