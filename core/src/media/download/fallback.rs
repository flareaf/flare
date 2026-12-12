//! When a progressive transfer may still go on as an ordinary signed read,
//! checked again with each nonce in hand just before every send; and the
//! failure of a copy a local reread found tampered, which wins over
//! whatever its writer meets next (docs/guidelines/envelopes.md E2, E12;
//! delivery.md D11–D13).

use std::path::Path;

use futures_util::future::BoxFuture;

use super::{cache_event, files};
use crate::blob::{BlobError, Sink, download};
use crate::clock::unix_millis;
use crate::engine::Core;
use crate::media::cache_access::owned_path;
use crate::media::progressive::{FileKey, Transfer};
use crate::outcome::AttachmentState;
use crate::session::{Failure, Net, Session};
use crate::store::StoreError;
use crate::store::attachments::incoming::{self, File};
use crate::store::attachments::progressive as stored;
use crate::store::chats::{self, ChatState};

impl Core {
    /// The ordinary signed read a progressive transfer falls back to (no
    /// token, a whole body, a 401 or 403), resuming from the verified part.
    /// `None` once the transfer may no longer run. The receipt is given up
    /// only as a signed send actually goes, which the relay then counts: a
    /// withdrawn fallback stays token-only, and a part already whole is
    /// checked on disk and read from nowhere.
    pub(super) async fn signed_fallback(
        &self,
        net: &Net,
        file: &File,
        path: &Path,
        transfer: &Transfer,
    ) -> Option<Result<(), BlobError>> {
        let begun = self
            .with_session(|session| self.may_fall_back(session, net, file, transfer))
            .await;
        match begun {
            Ok(Ok(true)) => (),
            Ok(Ok(false)) | Err(Failure::State) => return None,
            Ok(Err(error)) => return Some(Err(error)),
            Err(error) => return Some(Err(error.into())),
        }
        // Asked again with each nonce in hand, before every send.
        let proceed = || -> BoxFuture<'_, bool> {
            Box::pin(async {
                self.with_session(|session| {
                    let allowed =
                        matches!(self.may_fall_back(session, net, file, transfer)?, Ok(true));
                    if allowed && !files::part_complete(path, &file.blob) {
                        session.store.tx(|tx| stored::forget(tx, file))?;
                    }
                    Ok(allowed)
                })
                .await
                .unwrap_or(false)
            })
        };
        let progress = |done, total| self.progress_of(file, done, total);
        let sink = Sink::File(path);
        Some(download::fetch_checked(net, &file.blob, sink, &progress, &proceed).await)
    }

    /// Never a tampered copy (`Err(Tampered)`); `Ok(false)` once the
    /// session, the row's exact transfer or every want and Play demand is
    /// gone; not now (`Err(Interrupted)`) while the person is no longer an
    /// active member of the row's group.
    fn may_fall_back(
        &self,
        session: &Session,
        net: &Net,
        file: &File,
        transfer: &Transfer,
    ) -> Result<Result<bool, BlobError>, Failure> {
        if transfer.is_tampered() {
            return Ok(Err(BlobError::Tampered));
        }
        let conn = session.store.conn();
        if !self.downloads_enabled(session)
            || !session.owns_active_net(net)
            || !incoming::applicable(conn, file, unix_millis())?
        {
            return Ok(Ok(false));
        }
        // A removal commit leaves the MLS group loadable and only marks
        // the chat: both must still say member.
        let chat = chats::by_id(conn, &file.chat_id)?.ok_or(Failure::State)?;
        let live = matches!(chat.state, ChatState::Active | ChatState::Stranded);
        let group = session.mls.load_group(&chat.mls_group_id)?;
        if !live || !group.is_some_and(|group| group.is_active()) {
            return Ok(Err(BlobError::Interrupted));
        }
        Ok(Ok(true))
    }

    /// A local reread found this exact copy tampered (the lease reader
    /// calls this after `Transfer::tampered`): whatever the writer does
    /// next, retry, fallback or cancellation included, the row fails now,
    /// its copy and part are discarded and its receipt goes unpaid. The
    /// worker is woken to abort that writer; until it does, the writer's
    /// own checks find its row settled. Any other copy is left alone.
    pub(crate) async fn fail_tampered(&self, key: &FileKey, transfer_id: &str) {
        let dir = self.media_cache_dir();
        let _ = self
            .with_session(|session| {
                let conn = session.store.conn();
                let now = unix_millis();
                let Some(file) =
                    incoming::get(conn, &key.chat_id, &key.message_id, key.index, now)?.filter(
                        |row| {
                            matches!(
                                row.state,
                                AttachmentState::Remote
                                    | AttachmentState::Downloading
                                    | AttachmentState::Cached
                            ) && row.blob.digest == Some(key.digest)
                                && row.transfer_id.as_deref() == Some(transfer_id)
                        },
                    )
                else {
                    return Ok(());
                };
                let Some(path) = file.path.as_deref() else {
                    return Ok(());
                };
                if !owned_path(&dir, transfer_id, path) {
                    return Err(Failure::Store);
                }
                let me = session.identity;
                let event = session.store.tx(|tx| {
                    if !files::discard(path) {
                        return Err(StoreError::Db);
                    }
                    if !incoming::set_state(tx, &file, AttachmentState::Failed, Some(0))? {
                        return Ok(None);
                    }
                    stored::settle(tx, &file, AttachmentState::Failed)?;
                    cache_event(tx, file.chat_id.clone(), &file.message_id, &me).map(Some)
                })?;
                if let Some(event) = event {
                    self.emit(event);
                    self.inner.cache_settled.notify_waiters();
                    self.inner.cache_wake.notify_one();
                }
                Ok(())
            })
            .await;
    }
}
