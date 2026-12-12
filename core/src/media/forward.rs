//! Forward fresh ciphertext without the source room, under Q14 and Q31
//! (wireframe 9.5; docs/guidelines/envelopes.md E1–E4, E6, E10, delivery.md D11–D13;
//! text.md T5).

use std::io::{self, Write};
use std::sync::Arc;

use super::intake::{Completed, Described, Intakes};
use super::send::{Caption, Origin, Thread, commit_staged, queue_media};
use super::{MAX_FILES, MediaMeta, MediaSource};
use crate::clock::unix_millis;
use crate::engine::{Core, Loaded};
use crate::messages::forward::{self, DestinationError};
use crate::outcome::{AttachmentState, AttachmentView, DownloadAttachment, Event, ForwardMedia};
use crate::session::Net;
use crate::store::attachments;
use crate::store::chats::Chat;

struct Request<'a> {
    from: &'a str,
    message_id: &'a str,
    to: &'a [String],
}

struct SourceTicket {
    owner: Arc<Net>,
    rowid: i64,
    without_agents: bool,
}

impl Core {
    /// Validate the entire selection, then seal and queue a new copy per chat.
    pub async fn forward_media(&self, from: &str, message_id: &str, to: &[String]) -> ForwardMedia {
        let request = Request {
            from,
            message_id,
            to,
        };
        match self.forward_media_to(&request).await {
            Ok(count) => ForwardMedia::Queued { count },
            Err(outcome) => outcome,
        }
    }

    async fn forward_media_to(&self, request: &Request<'_>) -> Result<u32, ForwardMedia> {
        let (ticket, destinations, views) = self.plan_forward(request).await?;
        if destinations.is_empty() {
            return Ok(0);
        }
        let mut stamps = Vec::with_capacity(views.len());
        let mut inputs = Vec::with_capacity(views.len());
        for view in views {
            self.wait_media_cached(request.from, request.message_id, view.index)
                .await
                .map_err(download_error)?;
            let media = self
                .media_source(request.from, request.message_id, view.index)
                .await
                .ok_or_else(|| {
                    if self.media_known() {
                        ForwardMedia::NotFound
                    } else {
                        ForwardMedia::MediaOff
                    }
                })?;
            stamps.push((view.index, media.stamp().to_owned()));
            let (meta, described) = metadata(view);
            inputs.push((meta, described, media));
        }
        let files = Arc::clone(&self.inner.erasure.media_files)
            .read_owned()
            .await;
        self.with_session(|session| {
            if !session.owns_active_net(&ticket.owner) {
                return Err(crate::session::Failure::State);
            }
            Ok(())
        })
        .await
        .map_err(|_| ForwardMedia::NotFound)?;
        let core = self.clone();
        let staged = tokio::task::spawn_blocking(move || {
            let _files = files;
            StagedCopies::seal(core, destinations, inputs)
        })
        .await
        .map_err(|_| ForwardMedia::Failed)??;
        self.queue_forward(request, ticket, &stamps, staged).await
    }

    async fn plan_forward(
        &self,
        request: &Request<'_>,
    ) -> Result<(SourceTicket, Vec<String>, Vec<AttachmentView>), ForwardMedia> {
        if !self.media_known() {
            return Err(ForwardMedia::MediaOff);
        }
        let (guard, loaded) = self.session().await;
        let (Loaded::Ready, Some(session)) = (loaded, guard.as_ref()) else {
            return Err(ForwardMedia::Failed);
        };
        if !self.media_known() {
            return Err(ForwardMedia::MediaOff);
        }
        let (source, without_agents) = forward::source(
            session,
            request.from,
            request.message_id,
            forward::media_message,
        )
        .map_err(|_| ForwardMedia::Failed)?
        .ok_or(ForwardMedia::NotFound)?;
        let destinations =
            forward::destinations(session, request.from, request.to, without_agents, true)
                .map_err(destination_error)?
                .into_iter()
                .map(|chat| chat.id)
                .collect::<Vec<_>>();
        let ticket = SourceTicket {
            owner: Arc::clone(&session.net),
            rowid: source.rowid,
            without_agents,
        };
        if destinations.is_empty() {
            return Ok((ticket, destinations, Vec::new()));
        }
        let views = attachments::views(session.store.conn(), request.from, request.message_id)
            .map_err(|_| ForwardMedia::Failed)?;
        if !(1..=MAX_FILES).contains(&views.len()) {
            return Err(ForwardMedia::Failed);
        }
        if views.iter().any(|view| view.state == AttachmentState::Gone) {
            return Err(ForwardMedia::Gone);
        }
        Ok((ticket, destinations, views))
    }

    async fn queue_forward(
        &self,
        request: &Request<'_>,
        ticket: SourceTicket,
        stamps: &[(u32, String)],
        mut staged: StagedCopies,
    ) -> Result<u32, ForwardMedia> {
        let (mut guard, loaded) = self.session().await;
        let (Loaded::Ready, Some(session)) = (loaded, guard.as_mut()) else {
            return Err(ForwardMedia::Failed);
        };
        if !self.media_known() {
            return Err(ForwardMedia::MediaOff);
        }
        if !session.owns_active_net(&ticket.owner) {
            return Err(ForwardMedia::NotFound);
        }
        let (stored, source_forbids) = forward::source(
            session,
            request.from,
            request.message_id,
            forward::media_message,
        )
        .map_err(|_| ForwardMedia::Failed)?
        .filter(|(stored, _)| stored.rowid == ticket.rowid)
        .ok_or(ForwardMedia::NotFound)?;
        let without_agents = ticket.without_agents || source_forbids;
        let destinations =
            forward::destinations(session, request.from, request.to, without_agents, true)
                .map_err(destination_error)?;
        for (index, stamp) in stamps {
            if !self
                .media_source_current_in(session, request.from, request.message_id, *index, stamp)
                .map_err(|_| ForwardMedia::Failed)?
            {
                return Err(ForwardMedia::NotFound);
            }
        }
        // The worker needs this same session lock to reap unclaimed files. Keep
        // it through the handoff from intake registry to attachment rows.
        let copies = staged.take(&destinations)?;
        let me = session.identity;
        let at = unix_millis();
        if stored
            .message
            .expires_at
            .is_some_and(|expires| expires <= at)
        {
            return Err(ForwardMedia::NotFound);
        }
        // Only a caption format this release knows is carried on the copy.
        let format = crate::text::format::TextFormat::known(stored.text_format);
        let mut caption = stored.message.text;
        // A verified long form stays one (E10); its mentions are not carried.
        let long_form =
            attachments::long_form_verified(session.store.conn(), request.from, request.message_id)
                .map_err(|_| ForwardMedia::Failed)?
                && format.is_some();
        let count = destinations.len();
        let changes = session
            .save(|tx| {
                destinations
                    .iter()
                    .zip(&copies)
                    .enumerate()
                    .map(|(i, (chat, items))| {
                        let text = if i + 1 == count {
                            std::mem::take(&mut caption)
                        } else {
                            caption.clone()
                        };
                        let origin = Origin::Forwarded { without_agents };
                        let caption = Caption { text, format };
                        let thread = Thread {
                            long_form,
                            ..Thread::default()
                        };
                        let message =
                            queue_media(tx, chat, &me, items, caption, origin, at, thread)?;
                        Ok(Event::MessagesChanged {
                            chat_id: chat.id.clone(),
                            messages: vec![message],
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .map_err(|_| ForwardMedia::Failed)?;
        for items in copies {
            commit_staged(items);
        }
        drop(guard);
        for change in changes {
            self.emit(change);
        }
        self.emit(Event::ChatsChanged);
        self.inner.media_wake.notify_one();
        Ok(count as u32)
    }
}

/// Until `take`, each file is registered with the intake reaper and this
/// guard cancels every draft on any failure, including a cancelled command.
struct StagedCopies {
    core: Core,
    ids: Vec<Vec<String>>,
}

impl StagedCopies {
    fn seal(
        core: Core,
        destinations: Vec<String>,
        inputs: Vec<(MediaMeta, Described, MediaSource)>,
    ) -> Result<Self, ForwardMedia> {
        let dir = core.media_staging();
        let mut batch = Self {
            core,
            ids: Vec::with_capacity(destinations.len()),
        };
        let intakes = &batch.core.inner.intakes;
        for chat_id in destinations {
            let index = batch.ids.len();
            batch.ids.push(Vec::with_capacity(inputs.len()));
            let ids = &mut batch.ids[index];
            for (meta, described, source) in &inputs {
                let index = ids.len();
                ids.push(
                    intakes
                        .begin_copy(&dir, &chat_id, meta.clone())
                        .map_err(|_| ForwardMedia::Failed)?,
                );
                let transfer = &ids[index];
                let mut dest = SealWriter {
                    intakes,
                    transfer,
                    offset: 0,
                };
                source
                    .copy_plain(&mut dest)
                    .map_err(|_| ForwardMedia::Failed)?;
                intakes.finish(transfer).map_err(|_| ForwardMedia::Failed)?;
                // A PDF's count and cover ride on the fresh pointer (E10).
                intakes
                    .describe(transfer, described.clone())
                    .map_err(|_| ForwardMedia::Failed)?;
            }
        }
        Ok(batch)
    }

    fn take(&mut self, destinations: &[Chat]) -> Result<Vec<Vec<Completed>>, ForwardMedia> {
        let copies = destinations
            .iter()
            .zip(&self.ids)
            .map(|(chat, ids)| self.core.inner.intakes.take(&chat.id, ids))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| ForwardMedia::Failed)?;
        self.ids.clear();
        Ok(copies)
    }
}

impl Drop for StagedCopies {
    fn drop(&mut self) {
        for id in self.ids.iter().flatten() {
            let _ = self.core.inner.intakes.cancel(id);
        }
    }
}

struct SealWriter<'a> {
    intakes: &'a Intakes,
    transfer: &'a str,
    offset: u64,
}

impl Write for SealWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.offset = self
            .intakes
            .put_chunk(self.transfer, self.offset, bytes)
            .map_err(|_| io::Error::other("could not seal forwarded attachment"))?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn metadata(view: AttachmentView) -> (MediaMeta, Described) {
    let described = view
        .document
        .as_ref()
        .map_or_else(Described::default, |document| Described {
            pages: document.pages,
            protected: false,
            cover: document.cover.clone(),
            inspecting: false,
        });
    let meta = MediaMeta {
        name: view.name,
        media_type: view.media_type,
        size: view.size,
        width: view.width,
        height: view.height,
        duration_ms: view.duration_ms,
        waveform: view.waveform,
        thumbnail: view.thumbnail,
        alt: view.alt,
    };
    (meta, described)
}

fn download_error(outcome: DownloadAttachment) -> ForwardMedia {
    match outcome {
        DownloadAttachment::Gone => ForwardMedia::Gone,
        DownloadAttachment::NotFound => ForwardMedia::NotFound,
        DownloadAttachment::MediaOff => ForwardMedia::MediaOff,
        _ => ForwardMedia::Failed,
    }
}

fn destination_error(error: DestinationError) -> ForwardMedia {
    match error {
        DestinationError::NotAllowed(chat_id) => ForwardMedia::NotAllowed { chat_id },
        DestinationError::Failed => ForwardMedia::Failed,
    }
}
