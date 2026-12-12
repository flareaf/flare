//! A PDF is counted by core when it is sealed, and only an unprotected one
//! awaiting send takes its person's cover (docs/guidelines/envelopes.md
//! E10; docs/guidelines/app.md F2).

use flare_core::outcome::{MediaBegin, MediaCover, MediaFinish};
use flare_core::{Core, MediaMeta};

use super::fixture::{CHUNK, Pair, put};
use crate::support::pdf::{encrypted, pages};

const COVER: &str = "AAAAAAAA";

async fn seal(core: &Core, chat: &str, kind: &str, bytes: &[u8]) -> (String, MediaFinish) {
    let meta = MediaMeta {
        name: Some("Plan.pdf".into()),
        media_type: kind.into(),
        size: bytes.len() as u64,
        width: None,
        height: None,
        duration_ms: None,
        waveform: None,
        thumbnail: None,
        alt: None,
    };
    let MediaBegin::Ok { transfer_id } = core.media_begin(chat, meta, true).await else {
        panic!("a PDF intake starts");
    };
    let mut offset = 0;
    for chunk in bytes.chunks(CHUNK) {
        offset = put(core, &transfer_id, offset, chunk);
    }
    let finished = core.media_finish(&transfer_id).await;
    (transfer_id, finished)
}

#[tokio::test]
async fn pdf_finish_counts_pages_and_keeps_a_cover() {
    let pair = Pair::on(true).await;
    let (core, _) = pair.sender.open();
    let (transfer, finished) = seal(&core, &pair.chat, "application/pdf", &pages(30)).await;
    assert_eq!(
        finished,
        MediaFinish::Sealed {
            pages: Some(30),
            protected: false
        }
    );
    // Asking again reads the same sealed file again.
    assert_eq!(core.media_finish(&transfer).await, finished);
    assert_eq!(core.media_cover(&transfer, COVER.into()), MediaCover::Ok);
    for bad in ["", "AAAAA", "not+base64/", &"A".repeat(12_292)] {
        assert_eq!(core.media_cover(&transfer, bad.into()), MediaCover::Refused);
    }
    assert_eq!(
        core.media_cover("no-such-transfer", COVER.into()),
        MediaCover::Unknown
    );
}

#[tokio::test]
async fn pdf_protected_or_unreadable_still_seals() {
    let pair = Pair::on(true).await;
    let (core, _) = pair.sender.open();
    let (protected, finished) = seal(&core, &pair.chat, "application/pdf", &encrypted(2)).await;
    assert_eq!(
        finished,
        MediaFinish::Sealed {
            pages: Some(2),
            protected: true
        }
    );
    assert_eq!(
        core.media_cover(&protected, COVER.into()),
        MediaCover::Refused
    );
    let (broken, finished) = seal(&core, &pair.chat, "application/pdf", b"%PDF-1.7\nnothing").await;
    assert_eq!(
        finished,
        MediaFinish::Sealed {
            pages: None,
            protected: false
        }
    );
    assert_eq!(core.media_cover(&broken, COVER.into()), MediaCover::Ok);
    // Not a PDF by its type: no count, and no cover.
    let (other, finished) = seal(&core, &pair.chat, "application/zip", &pages(3)).await;
    assert_eq!(
        finished,
        MediaFinish::Sealed {
            pages: None,
            protected: false
        }
    );
    assert_eq!(core.media_cover(&other, COVER.into()), MediaCover::Refused);
}

#[tokio::test]
async fn pdf_cover_waits_for_the_seal_and_ends_with_the_send() {
    let pair = Pair::on(true).await;
    let (core, _) = pair.sender.open();
    let bytes = pages(3);
    let meta = MediaMeta {
        name: Some("Plan.pdf".into()),
        media_type: "application/pdf".into(),
        size: bytes.len() as u64,
        width: None,
        height: None,
        duration_ms: None,
        waveform: None,
        thumbnail: None,
        alt: None,
    };
    let MediaBegin::Ok { transfer_id } = core.media_begin(&pair.chat, meta, true).await else {
        panic!("a PDF intake starts");
    };
    assert_eq!(
        core.media_cover(&transfer_id, COVER.into()),
        MediaCover::Refused
    );
    put(&core, &transfer_id, 0, &bytes);
    assert!(matches!(
        core.media_finish(&transfer_id).await,
        MediaFinish::Sealed { pages: Some(3), .. }
    ));
    pair.queue(&core, std::slice::from_ref(&transfer_id), "")
        .await;
    assert_eq!(
        core.media_cover(&transfer_id, COVER.into()),
        MediaCover::Unknown
    );
}
