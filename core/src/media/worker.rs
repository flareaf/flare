//! Resume and settle outgoing encrypted attachments (docs/guidelines/delivery.md
//! D11–D13, D17; docs/guidelines/envelopes.md E1–E2, E6; wireframe 9.3).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rusqlite::Connection;
use tokio::task::{AbortHandle, Id, JoinSet};
use tokio::time::Instant;

use super::cache_access::{owned_directory, owned_file_name};
use crate::blob::{BlobError, BlobRef};

use crate::clock::{unix_millis, unix_seconds};
use crate::content::{Body, Envelope, Media};
use crate::engine::Core;
use crate::messages::render_one;
use crate::outcome::Event;
use crate::session::{Failure, Net, Session};
use crate::store::attachments::outgoing::{self, Pending};
use crate::store::messages::{self, State, Stored};
use crate::store::{StoreError, chats, outbox, uploads};

const PARALLEL_UPLOADS: usize = 3;
const RETRY_DELAY: Duration = Duration::from_secs(2);
const GC_PAGE: usize = 64;

struct Active {
    net: Arc<Net>,
    pending: Arc<Pending>,
    abort: AbortHandle,
}

impl Core {
    /// Owned by Core::run. Dropping the worker aborts the whole upload set;
    /// the message rows and upload checkpoints are the restart state.
    pub(crate) async fn run_media(&self) {
        let mut tasks = JoinSet::new();
        let mut active: HashMap<Id, Active> = HashMap::with_capacity(PARALLEL_UPLOADS);
        let mut deferred = HashMap::<String, Option<Instant>>::new();
        let mut owner: Option<Arc<Net>> = None;
        let mut swept = false;
        let dir = self.media_staging();
        let mut keep = tokio::time::interval(Duration::from_secs(3_600));
        keep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            if self.inner.erasure.paused() {
                break;
            }
            let wake = self.inner.media_wake.notified();
            let now = Instant::now();
            deferred.retain(|_, retry_at| retry_at.is_none_or(|retry_at| retry_at > now));
            let scan = self
                .with_session(|session| {
                    if session.agent.is_some() {
                        return Ok(None);
                    }
                    if owner
                        .as_ref()
                        .is_none_or(|net| !Arc::ptr_eq(net, &session.net))
                    {
                        owner = Some(Arc::clone(&session.net));
                        swept = false;
                        deferred.clear();
                    }
                    let enabled = self.media_known()
                        && session.net.registered()
                        && !session.net.access_lost();
                    let conn = session.store.conn();
                    let now_ms = unix_millis();
                    for upload in active.values() {
                        if !enabled
                            || !session.owns_active_net(&upload.net)
                            || !outgoing::applicable(conn, &upload.pending, now_ms)?
                        {
                            upload.abort.abort();
                        }
                    }
                    let mut again = collect_garbage(session, &dir)?;
                    if !swept {
                        swept = self.sweep_orphans(session.store.conn(), &dir)?;
                        again |= !swept;
                    }
                    let mut due = Vec::new();
                    if enabled && active.len() < PARALLEL_UPLOADS {
                        let excluded: Vec<_> = active
                            .values()
                            .map(|upload| upload.pending.transfer_id.as_str())
                            .chain(deferred.keys().map(String::as_str))
                            .collect();
                        due = outgoing::due(
                            session.store.conn(),
                            now_ms,
                            &excluded,
                            PARALLEL_UPLOADS - active.len(),
                        )?;
                    }
                    Ok(Some((Arc::clone(&session.net), due, again)))
                })
                .await;
            let again = match scan {
                Ok(Some((net, due, again))) => {
                    for pending in due {
                        let core = self.clone();
                        let upload_net = Arc::clone(&net);
                        let pending = Arc::new(pending);
                        let item = Arc::clone(&pending);
                        let abort =
                            tasks.spawn(async move { core.upload_media(&upload_net, &item).await });
                        active.insert(
                            abort.id(),
                            Active {
                                net: Arc::clone(&net),
                                pending,
                                abort,
                            },
                        );
                    }
                    again
                }
                // A change of session/registration rings media_wake. Only a
                // real storage failure needs a timer while idle.
                Ok(None) | Err(Failure::State) => false,
                Err(_) => true,
            };
            let retry_at = deferred.values().copied().flatten().min();
            tokio::select! {
                biased;
                () = self.inner.erasure.wait_paused() => break,
                joined = tasks.join_next_with_id(), if !tasks.is_empty() => {
                    match joined {
                        Some(Ok((id, delay))) => {
                            if let Some(work) = active.remove(&id)
                                && let Some(delay) = delay
                                && owner.as_ref().is_some_and(|net| Arc::ptr_eq(net, &work.net))
                            {
                                deferred.insert(
                                    work.pending.transfer_id.clone(),
                                    Instant::now().checked_add(delay),
                                );
                            }
                        }
                        Some(Err(error)) => { active.remove(&error.id()); }
                        None => {}
                    }
                }
                () = wake => {}
                _ = keep.tick() => super::storage::expire(self, unix_millis()).await,
                () = tokio::time::sleep_until(retry_at.unwrap_or(now)), if retry_at.is_some() => {}
                () = tokio::time::sleep(RETRY_DELAY), if again => {}
            }
        }
        tasks.shutdown().await;
    }

    async fn upload_media(&self, net: &Net, pending: &Pending) -> Option<Duration> {
        let upload = self.upload_attachment(net, pending).await;
        match &upload {
            Err(BlobError::Interrupted | BlobError::Unreachable) => return Some(RETRY_DELAY),
            Err(BlobError::Refused {
                status: 429 | 503,
                retry_after,
                ..
            }) => {
                return Some(
                    retry_after.map_or(RETRY_DELAY, |seconds| Duration::from_secs(seconds.max(1))),
                );
            }
            _ => {}
        }
        self.settle_media(net, pending, upload)
            .await
            .err()
            .map(|_| RETRY_DELAY)
    }

    async fn settle_media(
        &self,
        net: &Net,
        pending: &Pending,
        upload: Result<BlobRef, BlobError>,
    ) -> Result<(), Failure> {
        let changed = self
            .with_session(|session| {
                if !self.media_known() || !session.owns_active_net(net) {
                    return Ok(None);
                }
                let me = session.identity;
                session.save(|tx| {
                    if !outgoing::applicable(tx, pending, unix_millis())? {
                        return Ok(None);
                    }
                    let chat = chats::by_id(tx, &pending.chat_id)?.ok_or(StoreError::Db)?;
                    let queued = match upload {
                        Ok(blob) => {
                            if !outgoing::set_sent(tx, pending, &blob.blob_id)? {
                                return Err(StoreError::Db);
                            }
                            uploads::remove(tx, &pending.transfer_id)?;
                            true
                        }
                        Err(error) => {
                            if error == BlobError::Gone {
                                uploads::remove(tx, &pending.transfer_id)?;
                            }
                            if !outgoing::set_failed(tx, pending)? {
                                return Err(StoreError::Db);
                            }
                            messages::set_state(
                                tx,
                                &pending.chat_id,
                                &pending.message_id,
                                State::Failed,
                            )?;
                            false
                        }
                    };
                    let stored = messages::get(tx, &pending.chat_id, &pending.message_id)?
                        .ok_or(StoreError::Db)?;
                    let queued = queued && queue_completed(tx, &pending.chat_id, &stored)?;
                    let view = render_one(tx, &chat, &me, &stored)?;
                    Ok(Some((view, queued)))
                })
            })
            .await?;
        if let Some((message, queued)) = changed {
            self.emit(Event::MessagesChanged {
                chat_id: pending.chat_id.clone(),
                messages: vec![message],
            });
            if queued {
                self.inner.wake.notify_one();
            }
        }
        Ok(())
    }

    /// Failed or unfinished intakes can leave ciphertext with no row after
    /// the process dies. The session and intake locks protect both roots.
    fn sweep_orphans(&self, conn: &Connection, dir: &Path) -> Result<bool, Failure> {
        if !owned_directory(dir) {
            return Ok(false);
        }
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(true),
            Err(_) => return Ok(false),
        };
        let paths: HashSet<PathBuf> = outgoing::paths(conn)?.into_iter().collect();
        let mut clean = true;
        self.inner
            .intakes
            .with_staged_paths(|intakes| {
                for entry in entries {
                    let Ok(entry) = entry else {
                        clean = false;
                        continue;
                    };
                    let path = entry.path();
                    if sealed_file(&path)
                        && !paths.contains(&path)
                        && !intakes.contains(path.as_path())
                    {
                        match entry.file_type() {
                            Ok(kind) if kind.is_dir() => {}
                            Ok(_) => clean &= remove_file(&path),
                            Err(err) => clean &= err.kind() == ErrorKind::NotFound,
                        }
                    }
                }
            })
            .map_err(|_| Failure::Store)?;
        Ok(clean)
    }
}

fn queue_completed(tx: &Connection, chat_id: &str, stored: &Stored) -> Result<bool, StoreError> {
    let row = &stored.message;
    let Some(attachments) = outgoing::wire(tx, chat_id, &row.id)? else {
        return Ok(false);
    };
    let media = Media {
        attachments,
        caption: (!row.text.is_empty()).then(|| row.text.clone()),
        reply_to: row.reply_to.clone(),
        forwarded: row.forwarded,
        // A long form's resolved mentions, held on its file (E10).
        mentions: outgoing::mentions(tx, chat_id, &row.id)?,
    };
    // The caption's marker from the durable row, beside the caption (T5).
    let format =
        crate::text::format::TextFormat::known(stored.text_format).filter(|_| !row.text.is_empty());
    let wire = Envelope::new(row.id.clone(), row.at, Body::Media(media))
        .with_format(format)
        .to_bytes()
        .map_err(|_| StoreError::Db)?;
    if row.expires_at.is_some_and(|at| at <= unix_millis()) {
        return Ok(false);
    }
    let without_agents = outgoing::take_no_agents(tx, chat_id, &row.id)?;
    outbox::queue_message(tx, chat_id, Some(&row.id), &wire, unix_seconds())?;
    if without_agents {
        tx.execute(
            "INSERT INTO outbox_without_agents (seq) VALUES (?1)",
            [tx.last_insert_rowid()],
        )?;
    }
    Ok(true)
}

/// The attachment delete trigger records work even for expiry and cascades.
/// A failed unlink keeps its tombstone and checkpoint for a later pass.
pub(super) fn collect_garbage(session: &mut Session, dir: &Path) -> Result<bool, Failure> {
    let mut garbage = outgoing::garbage_under(session.store.conn(), dir, GC_PAGE)?;
    if garbage.is_empty() {
        return Ok(false);
    }
    if !owned_directory(dir) {
        return Ok(true);
    }
    let mut again = garbage.len() == GC_PAGE;
    garbage.retain(|(transfer, path)| {
        if !owned_file_name(dir, transfer, path) {
            return true;
        }
        let removed = remove_file(path);
        again |= !removed;
        removed
    });
    if !garbage.is_empty() {
        session.save(|tx| {
            for (transfer, path) in garbage {
                if owned_file_name(dir, &transfer, &path) {
                    uploads::remove(tx, &transfer)?;
                }
                outgoing::garbage_done(tx, &transfer)?;
            }
            Ok(())
        })?;
    }
    Ok(again)
}

fn sealed_file(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "sealed")
}

fn remove_file(path: &Path) -> bool {
    match fs::remove_file(path) {
        Ok(()) => true,
        Err(err) => err.kind() == ErrorKind::NotFound,
    }
}
