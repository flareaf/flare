//! Media input is accepted only on an enabled cell and staged as ciphertext
//! (docs/guidelines/app.md F2; envelopes.md E2; delivery.md D11–D13; T2, T3).

use std::path::PathBuf;

use super::intake::IntakeError;
use super::{MAX_COVER, MAX_THUMBNAIL, MAX_WAVEFORM, MediaMeta, receive::safe_type};
use crate::Core;
use crate::document::pdf;
use crate::outcome::{CancelMedia, MediaBegin, MediaCover, MediaFinish, PutChunk};
use crate::store::chats;

pub(crate) fn clean_file_name(raw: &str) -> Option<String> {
    crate::text::clean_label(raw, 255)
        .filter(|name| !name.contains(['/', '\\']) && !matches!(name.as_str(), "." | ".."))
}

/// An image description is at most this many bytes of cleaned UTF-8.
pub(crate) const MAX_ALT_BYTES: usize = 1024;

/// The raster formats a description may name; any other `image/` type is a
/// file to every reader (app/src/media/labels.ts keeps the same list).
const RASTER_TYPES: [&str; 7] = [
    "image/jpeg",
    "image/png",
    "image/gif",
    "image/webp",
    "image/heic",
    "image/heif",
    "image/avif",
];

/// An image description is kept for a recognised raster photo or GIF only,
/// cleaned as prose (T2): `Ok(None)` when nothing is left, `Err` when it is
/// too long or the file is no such picture. Intake refuses the error; a
/// received pointer drops only its description; a restore must hold exactly
/// the clean form.
pub(crate) fn clean_alt(media_type: &str, raw: &str) -> Result<Option<String>, ()> {
    let alt = crate::text::clean_text(raw);
    if alt.is_empty() {
        return Ok(None);
    }
    let picture = RASTER_TYPES
        .iter()
        .any(|kind| kind.eq_ignore_ascii_case(media_type));
    if !picture || alt.len() > MAX_ALT_BYTES {
        return Err(());
    }
    Ok(Some(alt))
}

#[cfg(test)]
#[test]
fn the_index_lists_the_same_raster_types() {
    let listed: Vec<_> = super::raster_sql!()
        .split(", ")
        .map(|kind| kind.trim_matches('\''))
        .collect();
    assert_eq!(listed, RASTER_TYPES);
}

pub(super) fn safe_encoded(text: &str, max: usize) -> bool {
    !text.is_empty()
        && text.len() <= max
        && text.len() % 4 != 1
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

impl MediaMeta {
    fn sanitized(mut self) -> Option<Self> {
        if !safe_type(&self.media_type) {
            return None;
        }
        self.media_type.make_ascii_lowercase();
        if let Some(name) = self.name.take() {
            self.name = Some(clean_file_name(&name)?);
        }
        self.thumbnail = self
            .thumbnail
            .filter(|value| safe_encoded(value, MAX_THUMBNAIL));
        self.waveform = self
            .waveform
            .filter(|value| safe_encoded(value, MAX_WAVEFORM));
        if let Some(alt) = self.alt.take() {
            self.alt = clean_alt(&self.media_type, &alt).ok()?;
        }
        Some(self)
    }
}

impl Core {
    /// Files in this directory are generated locally; they are never named by a peer.
    pub(crate) fn media_staging(&self) -> PathBuf {
        self.inner.settings.data_dir.join("blobs").join("outgoing")
    }

    pub async fn media_begin(&self, chat_id: &str, meta: MediaMeta, strip: bool) -> MediaBegin {
        if !self.media_known() {
            return MediaBegin::MediaOff;
        }
        let Some(meta) = meta.sanitized() else {
            return MediaBegin::Failed;
        };
        self.with_session(|session| {
            if !self.media_known() {
                return Ok(MediaBegin::MediaOff);
            }
            let Some(chat) = chats::target_by_id(session.store.conn(), chat_id)?
                .filter(|chat| !chat.internal && chat.group_id.is_some())
            else {
                return Ok(MediaBegin::NotFound);
            };
            if session.agent.is_some() || !super::send::can_post(session.store.conn(), &chat)? {
                return Ok(MediaBegin::Failed);
            }
            Ok(self.begin_intake(chat_id, meta, strip))
        })
        .await
        .unwrap_or(MediaBegin::Failed)
    }

    /// The small private master is not a chat attachment and needs no existing chat.
    pub async fn profile_photo_begin(&self, meta: MediaMeta) -> MediaBegin {
        use super::photos::{PROFILE_MAX_BYTES, PROFILE_SLOT};
        if !self.media_known() {
            return MediaBegin::MediaOff;
        }
        if meta.size == 0 || meta.size > PROFILE_MAX_BYTES {
            return MediaBegin::TooLarge;
        }
        if !meta.media_type.eq_ignore_ascii_case("image/jpeg") {
            return MediaBegin::Failed;
        }
        self.with_session(|session| {
            if !self.media_known() {
                return Ok(MediaBegin::MediaOff);
            }
            if session.agent.is_some() || !session.net.registered() {
                return Ok(MediaBegin::Failed);
            }
            Ok(self.begin_intake(
                PROFILE_SLOT,
                MediaMeta {
                    size: meta.size,
                    media_type: "image/jpeg".into(),
                    name: None,
                    width: None,
                    height: None,
                    duration_ms: None,
                    waveform: None,
                    thumbnail: None,
                    alt: None,
                },
                true,
            ))
        })
        .await
        .unwrap_or(MediaBegin::Failed)
    }

    fn begin_intake(&self, owner: &str, meta: MediaMeta, strip: bool) -> MediaBegin {
        match self
            .inner
            .intakes
            .begin(&self.media_staging(), owner, meta, strip)
        {
            Ok(transfer_id) => MediaBegin::Ok { transfer_id },
            Err(IntakeError::TooLarge) => MediaBegin::TooLarge,
            Err(_) => MediaBegin::Failed,
        }
    }

    pub fn put_chunk(&self, transfer_id: &str, offset: u64, bytes: &[u8]) -> PutChunk {
        if !self.media_known() {
            let _ = self.inner.intakes.cancel(transfer_id);
            return PutChunk::Failed;
        }
        match self.inner.intakes.put_chunk(transfer_id, offset, bytes) {
            Ok(received) => PutChunk::Ok { received },
            Err(IntakeError::Offset { expected }) => PutChunk::Offset { expected },
            Err(IntakeError::Unknown) => PutChunk::Unknown,
            Err(IntakeError::Unreadable) => PutChunk::Unreadable,
            Err(_) => PutChunk::Failed,
        }
    }

    pub async fn media_finish(&self, transfer_id: &str) -> MediaFinish {
        if !self.media_known() {
            let _ = self.inner.intakes.cancel(transfer_id);
            return MediaFinish::Failed;
        }
        // A PDF stays out of sends and covers until it has been read.
        let _ = self.inner.intakes.hold_for_inspection(transfer_id);
        let finished = match self.inner.intakes.finish(transfer_id) {
            Ok(()) => self.read_sealed(transfer_id).await,
            Err(IntakeError::Short) => MediaFinish::Short,
            Err(IntakeError::Unknown) => MediaFinish::Unknown,
            Err(IntakeError::Unreadable) => MediaFinish::Unreadable,
            Err(_) => MediaFinish::Failed,
        };
        let _ = self.inner.intakes.inspected(transfer_id);
        finished
    }

    /// A sealed PDF is counted by core, never by the webview, off the
    /// intake lock and the async runtime; the count rides on its pointer
    /// (E10). A file the reader refuses is still sent, as a file.
    async fn read_sealed(&self, transfer_id: &str) -> MediaFinish {
        let unread = MediaFinish::Sealed {
            pages: None,
            protected: false,
        };
        let Ok(Some(source)) = self.inner.intakes.staged_pdf(transfer_id) else {
            return unread;
        };
        let Ok(facts) = tokio::task::spawn_blocking(move || pdf::inspect(&source)).await else {
            return unread;
        };
        let (pages, protected) = match facts {
            Ok(facts) => (Some(facts.pages), facts.protected),
            Err(pdf::PdfError::Encrypted) => (None, true),
            Err(_) => (None, false),
        };
        match self.inner.intakes.set_pdf(transfer_id, pages, protected) {
            Ok(()) => MediaFinish::Sealed { pages, protected },
            Err(IntakeError::Unknown) => MediaFinish::Unknown,
            Err(_) => MediaFinish::Failed,
        }
    }

    /// The person's cover of a sealed PDF, drawn by their app from the
    /// file they chose, kept for its pointer (E10).
    pub fn media_cover(&self, transfer_id: &str, cover: String) -> MediaCover {
        if !self.media_known() || !safe_encoded(&cover, MAX_COVER) {
            return MediaCover::Refused;
        }
        match self.inner.intakes.set_cover(transfer_id, cover) {
            Ok(true) => MediaCover::Ok,
            Err(IntakeError::Unknown) => MediaCover::Unknown,
            Ok(false) | Err(_) => MediaCover::Refused,
        }
    }

    /// Only unfinished intake is cancelled. A committed send no longer owns an intake id.
    pub fn cancel_intake(&self, transfer_id: &str) -> CancelMedia {
        match self.inner.intakes.cancel(transfer_id) {
            Ok(()) => CancelMedia::Cancelled,
            Err(IntakeError::Unknown) => CancelMedia::NotFound,
            Err(_) => CancelMedia::Failed,
        }
    }
}
