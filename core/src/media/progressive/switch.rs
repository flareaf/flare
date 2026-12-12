//! The same Play going on to the whole copy (docs/guidelines/app.md F6,
//! F8; envelopes.md E2, E12): after `fallback`, a codec the device refuses
//! or a decoder error, the caller continues its open attempt instead of
//! asking for a download. In one step under the session lock this refuses
//! a copy that failed its check, failed during this Play, or was replaced
//! or cleared; otherwise it makes the row wanted as a tap does, ends the
//! attempt's lease and demand, and closes the attempt. A row that had
//! failed before the Play began is that Play's retry, as in task 18.

use std::fs;

use super::FileKey;
use crate::clock::unix_millis;
use crate::engine::Core;
use crate::media::download::cache_event;
use crate::outcome::{AttachmentState, DownloadAttachment};
use crate::store::attachments::demand;
use crate::store::attachments::incoming::{self, File};

impl Core {
    /// Continue the open attempt `attempt_id` with the whole verified copy.
    pub async fn continue_video_playback(&self, attempt_id: &str) -> DownloadAttachment {
        let leases = &self.inner.playback;
        let Some(attempt) = leases.snapshot(attempt_id) else {
            return DownloadAttachment::Gone;
        };
        let answer = self
            .with_session(|session| {
                if !leases.is_open(attempt.seq) || !session.owns_active_net(&attempt.net) {
                    return Ok(DownloadAttachment::Gone);
                }
                let key = &attempt.key;
                let conn = session.store.conn();
                let now = unix_millis();
                let current = incoming::get(conn, &key.chat_id, &key.message_id, key.index, now)?;
                let answer = match current {
                    _ if !self.media_known() => DownloadAttachment::MediaOff,
                    _ if session.agent.is_some() => DownloadAttachment::NotFound,
                    None if incoming::unavailable(
                        conn,
                        &key.chat_id,
                        &key.message_id,
                        key.index,
                        now,
                    )? =>
                    {
                        DownloadAttachment::Gone
                    }
                    None => DownloadAttachment::NotFound,
                    Some(file) => {
                        let replaced = FileKey::of(&file).as_ref() != Some(key)
                            || attempt
                                .transfer_id
                                .as_deref()
                                .is_some_and(|held| file.transfer_id.as_deref() != Some(held));
                        let tampered = attempt
                            .transfer
                            .as_ref()
                            .is_some_and(|transfer| transfer.is_tampered());
                        if replaced {
                            DownloadAttachment::Gone
                        } else if tampered {
                            DownloadAttachment::Failed
                        } else {
                            self.whole(session, &file, attempt.retry)?
                        }
                    }
                };
                // Whatever the answer, this Play is done with its lease.
                let demand = leases.close(attempt.seq);
                if let Some(demand) = demand.filter(|key| !leases.holds_demand(key)) {
                    let me = session.identity;
                    let event = session.store.tx(|tx| {
                        if !demand::lower(tx, &demand.copy(), unix_millis())? {
                            return Ok(None);
                        }
                        cache_event(tx, demand.chat_id.clone(), &demand.message_id, &me).map(Some)
                    })?;
                    if let Some(event) = event {
                        self.emit(event);
                    }
                }
                Ok(answer)
            })
            .await
            .unwrap_or(DownloadAttachment::Failed);
        self.wake_cache();
        answer
    }

    /// The current row's answer, as `download_attachment` gives it, except
    /// that a failed row is refused unless the Play began on it.
    fn whole(
        &self,
        session: &mut crate::session::Session,
        file: &File,
        retry: bool,
    ) -> Result<DownloadAttachment, crate::session::Failure> {
        match file.state {
            AttachmentState::Cached if self.cached_copy(file) => {
                return Ok(DownloadAttachment::Cached);
            }
            AttachmentState::Cached if file.blob.blob_id.is_empty() => {
                return Ok(DownloadAttachment::Gone);
            }
            AttachmentState::Gone => return Ok(DownloadAttachment::Gone),
            AttachmentState::Uploading => return Ok(DownloadAttachment::NotFound),
            AttachmentState::Failed if !retry => return Ok(DownloadAttachment::Failed),
            _ if !session.net.registered() => return Ok(DownloadAttachment::Failed),
            _ => (),
        }
        if file.wanted == 2
            && !matches!(
                file.state,
                AttachmentState::Cached | AttachmentState::Failed
            )
        {
            return Ok(DownloadAttachment::Queued);
        }
        let me = session.identity;
        let (chat_id, message_id, index) = (&file.chat_id, &file.message_id, file.index);
        let event = session.store.tx(|tx| {
            if !incoming::want(tx, chat_id, message_id, index, unix_millis())? {
                return Ok(None);
            }
            cache_event(tx, chat_id.clone(), message_id, &me).map(Some)
        })?;
        Ok(match event {
            Some(event) => {
                // Told before the lock goes, in commit order.
                self.emit(event);
                DownloadAttachment::Queued
            }
            None => DownloadAttachment::NotFound,
        })
    }

    fn cached_copy(&self, file: &File) -> bool {
        file.transfer_id
            .as_deref()
            .zip(file.path.as_deref())
            .is_some_and(|(transfer, path)| {
                self.valid_media_path(transfer, path)
                    && fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file())
            })
    }
}
