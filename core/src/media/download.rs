//! Request and await ciphertext-only attachment caching (docs/guidelines/app.md
//! F2–F3, F6; envelopes.md E2–E3; delivery.md D11–D13; wireframes 9.3, 9.8).

pub(crate) mod files;
mod worker;

use std::fs;
use std::sync::Arc;
use std::time::Duration;

use rusqlite::Connection;

use crate::clock::unix_millis;
use crate::engine::Core;
use crate::messages::render_one;
use crate::outcome::{AttachmentState, DownloadAttachment, Event, Network, SetNetwork};
use crate::session::{Failure, Net};
use crate::store::attachments::incoming::{self, File};
use crate::store::{StoreError, chats, messages};

use super::prefs;

const WAIT_LIMIT: Duration = Duration::from_secs(120);
const WAIT_FALLBACK: Duration = Duration::from_secs(2);

impl Core {
    /// A tap overrides auto-download policy without starting a second transfer.
    pub async fn download_attachment(
        &self,
        chat_id: &str,
        message_id: &str,
        index: u32,
    ) -> DownloadAttachment {
        match self.request_download(chat_id, message_id, index).await {
            Ok(_) => DownloadAttachment::Queued,
            Err(status) => status,
        }
    }

    pub async fn set_network(&self, kind: Network) -> SetNetwork {
        let changed = self
            .with_session(|session| {
                if session.agent.is_some() {
                    return Err(Failure::State);
                }
                let me = session.identity;
                let events = session.store.tx(|tx| {
                    if prefs::current_network(tx)? == kind {
                        return Ok(Vec::new());
                    }
                    prefs::set_network(tx, kind)?;
                    prefs::refresh_wants(tx)?
                        .into_iter()
                        .map(|(chat, message)| cache_event(tx, chat, &message, &me))
                        .collect::<Result<Vec<_>, StoreError>>()
                })?;
                // Told before the lock goes, in commit order: a transfer these
                // wake cannot settle and publish ahead of them.
                for event in events {
                    self.emit(event);
                }
                Ok(())
            })
            .await;
        if changed.is_err() {
            return SetNetwork::Failed;
        }
        self.inner.cache_settled.notify_waiters();
        self.inner.cache_wake.notify_one();
        SetNetwork::Ok
    }

    /// Forward waits for the exact attachment it requested, not a replacement
    /// using the same message coordinates after a deletion or account change.
    pub(crate) async fn wait_media_cached(
        &self,
        chat_id: &str,
        message_id: &str,
        index: u32,
    ) -> Result<(), DownloadAttachment> {
        let (net, requested) = match self.request_download(chat_id, message_id, index).await {
            Ok(request) => request,
            Err(DownloadAttachment::Cached) => return Ok(()),
            Err(status) => return Err(status),
        };
        tokio::time::timeout(WAIT_LIMIT, async {
            loop {
                let signal = self.inner.cache_settled.notified();
                tokio::pin!(signal);
                signal.as_mut().enable();
                let status = self
                    .with_session(|session| {
                        if !self.media_known() {
                            return Ok(DownloadAttachment::MediaOff);
                        }
                        if !Arc::ptr_eq(&session.net, &net) {
                            return Ok(DownloadAttachment::NotFound);
                        }
                        let current = incoming::get(
                            session.store.conn(),
                            chat_id,
                            message_id,
                            index,
                            unix_millis(),
                        )?;
                        Ok(match current {
                            Some(file) if file.blob == requested.blob => match file.state {
                                AttachmentState::Cached if self.cached_file_exists(&file) => {
                                    DownloadAttachment::Cached
                                }
                                AttachmentState::Gone => DownloadAttachment::Gone,
                                AttachmentState::Failed | AttachmentState::Cached => {
                                    DownloadAttachment::Failed
                                }
                                _ if !session.net.registered() => DownloadAttachment::Failed,
                                _ if file.wanted == 0 => DownloadAttachment::Failed,
                                _ => DownloadAttachment::Queued,
                            },
                            _ => DownloadAttachment::NotFound,
                        })
                    })
                    .await
                    .unwrap_or_else(request_failure);
                match status {
                    DownloadAttachment::Cached => return Ok(()),
                    DownloadAttachment::Queued => (),
                    status => return Err(status),
                }
                tokio::select! {
                    () = &mut signal => {}
                    () = tokio::time::sleep(WAIT_FALLBACK) => {}
                }
            }
        })
        .await
        .unwrap_or(Err(DownloadAttachment::Failed))
    }

    async fn request_download(
        &self,
        chat_id: &str,
        message_id: &str,
        index: u32,
    ) -> Result<(Arc<Net>, File), DownloadAttachment> {
        let mut changed = None;
        let mut saved = false;
        let request = self
            .with_session(|session| {
                if !self.media_known() {
                    return Ok(Err(DownloadAttachment::MediaOff));
                }
                if session.agent.is_some() {
                    return Ok(Err(DownloadAttachment::NotFound));
                }
                let now = unix_millis();
                let Some(file) =
                    incoming::get(session.store.conn(), chat_id, message_id, index, now)?
                else {
                    let unavailable = incoming::unavailable(
                        session.store.conn(),
                        chat_id,
                        message_id,
                        index,
                        now,
                    )?;
                    return Ok(Err(if unavailable {
                        DownloadAttachment::Gone
                    } else {
                        DownloadAttachment::NotFound
                    }));
                };
                match file.state {
                    AttachmentState::Cached if self.cached_file_exists(&file) => {
                        return Ok(Err(DownloadAttachment::Cached));
                    }
                    AttachmentState::Cached if file.blob.blob_id.is_empty() => {
                        return Ok(Err(DownloadAttachment::Gone));
                    }
                    AttachmentState::Gone => return Ok(Err(DownloadAttachment::Gone)),
                    AttachmentState::Uploading => return Ok(Err(DownloadAttachment::NotFound)),
                    _ if !session.net.registered() => return Ok(Err(DownloadAttachment::Failed)),
                    _ => (),
                }
                if file.wanted != 2 {
                    let me = session.identity;
                    let (wanted, event) = session.store.tx(|tx| {
                        let wanted = incoming::want(tx, chat_id, message_id, index, now)?;
                        let view_changes = matches!(
                            file.state,
                            AttachmentState::Cached | AttachmentState::Failed
                        ) || (file.state == AttachmentState::Downloading
                            && file.wanted == 0);
                        let event = if wanted && view_changes {
                            Some(cache_event(tx, chat_id.to_owned(), message_id, &me)?)
                        } else {
                            None
                        };
                        Ok((wanted, event))
                    })?;
                    if !wanted {
                        return Ok(Err(DownloadAttachment::NotFound));
                    }
                    changed = event;
                    saved = true;
                }
                Ok(Ok((Arc::clone(&session.net), file)))
            })
            .await
            .map_err(request_failure)?;
        if let Some(event) = changed {
            self.emit(event);
        }
        if saved {
            self.inner.cache_settled.notify_waiters();
        }
        if request.is_ok() {
            self.inner.cache_wake.notify_one();
        }
        request
    }

    fn cached_file_exists(&self, file: &File) -> bool {
        file.transfer_id
            .as_deref()
            .zip(file.path.as_deref())
            .is_some_and(|(transfer, path)| {
                self.valid_media_path(transfer, path)
                    && fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file())
            })
    }
}

pub(crate) fn cache_event(
    conn: &Connection,
    chat_id: String,
    message_id: &str,
    me: &[u8; 32],
) -> Result<Event, StoreError> {
    let chat = chats::by_id(conn, &chat_id)?.ok_or(StoreError::Db)?;
    let stored = messages::get(conn, &chat_id, message_id)?.ok_or(StoreError::Db)?;
    let message = render_one(conn, &chat, me, &stored)?;
    Ok(Event::MessagesChanged {
        chat_id,
        messages: vec![message],
    })
}

fn request_failure(error: Failure) -> DownloadAttachment {
    match error {
        Failure::State => DownloadAttachment::NotFound,
        _ => DownloadAttachment::Failed,
    }
}
