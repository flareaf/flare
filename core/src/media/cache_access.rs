//! Only a current local attachment can open ciphertext for playback or Save
//! (docs/guidelines/envelopes.md E2–E3; delivery.md D11–D13; wireframe 9.4).

use std::fs;
use std::path::{Path, PathBuf};

use zeroize::Zeroizing;

use super::outcome::AttachmentState;
use super::source::{MediaSource, MediaSourceFields};
use crate::Core;
use crate::blob::padme::sealed_len;
use crate::clock::unix_millis;
use crate::codec::b64url;
use crate::session::{Failure, Session};
use crate::store::attachments::incoming;

pub(super) fn owned_directory(dir: &Path) -> bool {
    dir.parent()
        .into_iter()
        .chain([dir])
        .all(|path| match fs::symlink_metadata(path) {
            Ok(meta) => meta.is_dir(),
            Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        })
}

/// Generated filenames can never name an external file or another transfer.
pub(super) fn owned_file_name(dir: &Path, transfer_id: &str, path: &Path) -> bool {
    path.parent() == Some(dir)
        && crate::history::valid_message_id(transfer_id)
        && path
            .extension()
            .is_some_and(|extension| extension == "sealed")
        && path.file_stem().is_some_and(|stem| stem == transfer_id)
}

pub(crate) fn owned_path(dir: &Path, transfer_id: &str, path: &Path) -> bool {
    owned_file_name(dir, transfer_id, path) && owned_directory(dir)
}

impl Core {
    pub(crate) fn media_cache_dir(&self) -> PathBuf {
        self.inner.settings.data_dir.join("media")
    }

    pub(crate) fn valid_media_path(&self, transfer_id: &str, path: &Path) -> bool {
        owned_path(&self.media_cache_dir(), transfer_id, path)
            || owned_path(&self.media_staging(), transfer_id, path)
    }

    pub async fn media_source(
        &self,
        chat_id: &str,
        message_id: &str,
        index: u32,
    ) -> Option<MediaSource> {
        self.with_session(|session| self.media_source_in(session, chat_id, message_id, index))
            .await
            .ok()
            .flatten()
    }

    pub(crate) fn media_source_in(
        &self,
        session: &Session,
        chat_id: &str,
        message_id: &str,
        index: u32,
    ) -> Result<Option<MediaSource>, Failure> {
        if !self.media_known() || session.agent.is_some() {
            return Ok(None);
        }
        let Some(file) = incoming::get(
            session.store.conn(),
            chat_id,
            message_id,
            index,
            unix_millis(),
        )?
        .filter(|file| file.state == AttachmentState::Cached) else {
            return Ok(None);
        };
        let (Some(transfer), Some(path), Some(digest)) =
            (file.transfer_id, file.path, file.blob.digest)
        else {
            return Ok(None);
        };
        if !self.valid_media_path(&transfer, &path)
            || !fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file())
        {
            return Ok(None);
        }
        Ok(Some(MediaSource::new(MediaSourceFields {
            name: file.meta.name,
            media_type: file.meta.media_type,
            plain_len: file.blob.plain_len,
            sealed_len: sealed_len(file.blob.plain_len),
            path,
            key: Zeroizing::new(file.blob.key),
            stamp: b64url(&digest),
        })))
    }

    /// An erase, expired deadline or replaced copy invalidates an open read.
    pub async fn media_source_is_current(
        &self,
        chat_id: &str,
        message_id: &str,
        index: u32,
        stamp: &str,
    ) -> bool {
        self.with_session(|session| {
            self.media_source_current_in(session, chat_id, message_id, index, stamp)
        })
        .await
        .unwrap_or(false)
    }

    pub(crate) fn media_source_current_in(
        &self,
        session: &Session,
        chat_id: &str,
        message_id: &str,
        index: u32,
        stamp: &str,
    ) -> Result<bool, Failure> {
        if !self.media_known() || session.agent.is_some() {
            return Ok(false);
        }
        let Some(digest) = super::receive::decode_32(stamp) else {
            return Ok(false);
        };
        Ok(incoming::source_is_current(
            session.store.conn(),
            chat_id,
            message_id,
            index,
            &digest,
            unix_millis(),
        )?)
    }
}
