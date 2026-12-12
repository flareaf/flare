//! Who may hold and use a lease (docs/guidelines/app.md F8; envelopes.md
//! E2, E3, E12): a registered person, not an agent, still an active member
//! of the exact MLS group the row arrived in, for a current row of the
//! same digest and transfer. Checked as a Play is admitted, as its lease
//! is minted and as the last step before any read returns bytes. Whole
//! cached copies play as before, without this check.

use std::sync::Arc;

use super::job::Writer;
use super::{FileKey, MP4, View};
use crate::blob::padme::sealed_len;
use crate::blob::segments::Commitments;
use crate::clock::unix_millis;
use crate::engine::Core;
use crate::link::address_host;
use crate::outcome::{AttachmentState, BeginVideoPlayback};
use crate::session::{Failure, Session};
use crate::store::attachments::incoming;
use crate::store::attachments::progressive as stored;
use crate::store::chats;

/// What admission makes of a Play.
pub(super) enum Admit {
    /// Ask the worker for a lease on this row.
    Lease {
        key: FileKey,
        transfer_id: Option<String>,
    },
    /// Play the whole copy, answering `answer`; the attempt stays open
    /// for its continuation. `retry` when the row had failed.
    Whole {
        key: FileKey,
        transfer_id: Option<String>,
        retry: bool,
        answer: BeginVideoPlayback,
    },
    /// Nothing to play or continue.
    Answer(BeginVideoPlayback),
}

impl Core {
    pub(super) fn admit(
        &self,
        session: &Session,
        chat_id: &str,
        message_id: &str,
        index: u32,
    ) -> Result<Admit, Failure> {
        if !self.media_known() {
            return Ok(Admit::Answer(BeginVideoPlayback::MediaOff));
        }
        if session.agent.is_some() || !session.net.registered() {
            return Ok(Admit::Answer(BeginVideoPlayback::NotFound));
        }
        let conn = session.store.conn();
        let now = unix_millis();
        let Some(file) = incoming::get(conn, chat_id, message_id, index, now)? else {
            let gone = incoming::unavailable(conn, chat_id, message_id, index, now)?;
            return Ok(Admit::Answer(if gone {
                BeginVideoPlayback::Gone
            } else {
                BeginVideoPlayback::NotFound
            }));
        };
        let Some(key) = FileKey::of(&file) else {
            return Ok(Admit::Answer(BeginVideoPlayback::Fallback));
        };
        let whole = |retry, answer| Admit::Whole {
            key: key.clone(),
            transfer_id: file.transfer_id.clone(),
            retry,
            answer,
        };
        match file.state {
            AttachmentState::Gone => return Ok(Admit::Answer(BeginVideoPlayback::Gone)),
            AttachmentState::Uploading => return Ok(Admit::Answer(BeginVideoPlayback::NotFound)),
            // A whole copy plays as task 18 plays it; no lease is needed.
            AttachmentState::Cached => return Ok(whole(false, BeginVideoPlayback::Cached)),
            AttachmentState::Sent => return Ok(whole(false, BeginVideoPlayback::Fallback)),
            // A copy that failed its check is retried only as task 18
            // retries it: whole, by the person's own Play.
            AttachmentState::Failed => return Ok(whole(true, BeginVideoPlayback::Fallback)),
            AttachmentState::Remote | AttachmentState::Downloading => (),
        }
        let Some(chat) = chats::by_id(conn, chat_id)? else {
            return Ok(Admit::Answer(BeginVideoPlayback::NotFound));
        };
        if !member(session, &chat)? {
            return Ok(Admit::Answer(BeginVideoPlayback::NotFound));
        }
        let home = chat.group_id.as_deref().and_then(address_host);
        let eligible = file.meta.media_type.eq_ignore_ascii_case(MP4)
            && home.is_some()
            && home == address_host(&file.blob.blob_id)
            && stored::commitments(conn, &file)?
                .and_then(|bytes| Commitments::from_stored(bytes, sealed_len(file.blob.plain_len)))
                .is_some();
        Ok(if eligible {
            Admit::Lease {
                transfer_id: file.transfer_id.clone(),
                key,
            }
        } else {
            whole(false, BeginVideoPlayback::Fallback)
        })
    }

    /// The lease's view of the copy `writer` verified, for attempt
    /// `attempt`: none unless the current row is that exact copy, written
    /// for this session.
    pub(super) fn lease_view(
        &self,
        session: &Session,
        key: &FileKey,
        writer: &Writer,
        attempt: u64,
    ) -> Result<Option<View>, Failure> {
        let conn = session.store.conn();
        let Some(file) = incoming::get(
            conn,
            &key.chat_id,
            &key.message_id,
            key.index,
            unix_millis(),
        )?
        else {
            return Ok(None);
        };
        let Some(chat) = chats::by_id(conn, &key.chat_id)? else {
            return Ok(None);
        };
        if FileKey::of(&file).as_ref() != Some(key)
            || !writer.writes(&session.net, &file)
            || session.agent.is_some()
            || !member(session, &chat)?
        {
            return Ok(None);
        }
        let commitments = stored::commitments(conn, &file)?
            .and_then(|bytes| Commitments::from_stored(bytes, sealed_len(file.blob.plain_len)));
        let (Some(commitments), Some(transfer_id), Some(path)) =
            (commitments, file.transfer_id.clone(), file.path.clone())
        else {
            return Ok(None);
        };
        Ok(Some(View {
            file: key.clone(),
            mls_group_id: chat.mls_group_id,
            net: Arc::clone(&session.net),
            transfer_id,
            path,
            key: zeroize::Zeroizing::new(file.blob.key),
            commitments,
            plain_len: file.blob.plain_len,
            transfer: Arc::clone(&writer.transfer),
            in_flight: Arc::default(),
            attempt,
            revoked: Arc::default(),
        }))
    }

    /// The lease's account, membership, row, digest, transfer and cutoff
    /// are all still the ones it was minted for.
    pub(super) async fn lease_current(&self, view: &View) -> bool {
        self.with_session(|session| {
            if !session.owns_active_net(&view.net) || session.agent.is_some() || !self.media_known()
            {
                return Ok(false);
            }
            let file = &view.file;
            let conn = session.store.conn();
            let Some(chat) = chats::by_id(conn, &file.chat_id)? else {
                return Ok(false);
            };
            if chat.mls_group_id != view.mls_group_id || !member(session, &chat)? {
                return Ok(false);
            }
            let now = unix_millis();
            Ok(
                incoming::get(conn, &file.chat_id, &file.message_id, file.index, now)?.is_some_and(
                    |row| {
                        row.blob.digest == Some(file.digest)
                            && row.transfer_id.as_deref() == Some(view.transfer_id.as_str())
                            && row.path.as_deref() == Some(view.path.as_path())
                            && matches!(
                                row.state,
                                AttachmentState::Downloading | AttachmentState::Cached
                            )
                    },
                ),
            )
        })
        .await
        .unwrap_or(false)
    }

    /// The final word before bytes leave: the row and membership as above,
    /// then, with no await after it, the lease itself is still live and
    /// its copy still a source.
    pub(super) async fn authorized(&self, view: &View) -> bool {
        self.lease_current(view).await
            && self.inner.playback.is_current(view)
            && view.transfer.serving()
    }
}

/// This device is still an active member of the chat's exact group: the
/// chat is not removed or leaving (a removal commit marks only the chat),
/// and its MLS group is live.
fn member(session: &Session, chat: &chats::Chat) -> Result<bool, Failure> {
    Ok(matches!(
        chat.state,
        chats::ChatState::Active | chats::ChatState::Stranded
    ) && session
        .mls
        .load_group(&chat.mls_group_id)?
        .is_some_and(|group| group.is_active()))
}
