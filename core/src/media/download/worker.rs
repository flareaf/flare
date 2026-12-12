//! Resume up to two bound cache downloads (docs/guidelines/delivery.md
//! D11–D13; envelopes.md E2–E3; app.md F6; wireframes 9.3, 9.8).

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tokio::task::{AbortHandle, Id, JoinSet};
use tokio::time::Instant;

use crate::blob::{Auth, BlobError, Sink, download};
use crate::clock::unix_millis;
use crate::engine::Core;
use crate::link::address_host;
use crate::media::cache_access::owned_path;
use crate::outcome::{AttachmentState, Event};
use crate::session::{Failure, Net, Session};
use crate::store::attachments::incoming::{self, File};
use crate::store::attachments::progressive as stored;
use crate::store::{StoreError, chats};

use super::{cache_event, files};

// The verified-prefix writer of a Play's row (envelopes.md E12): a child of
// this worker, which stays the one owner of every transfer.
#[cfg(feature = "progressive-video")]
#[path = "progressive.rs"]
mod progressive;
// Its ordinary signed fallback, checked before every send, and the
// failure of a copy a local reread found tampered.
#[cfg(feature = "progressive-video")]
#[path = "fallback.rs"]
mod fallback;
// The one payer of the receipts progressive transfers owe (D13), in
// every build: a rollback strands none.
#[path = "receipts.rs"]
mod receipts;

const PARALLEL: usize = 2;
const RETRY: Duration = Duration::from_secs(2);

struct Active {
    net: Arc<Net>,
    file: Arc<File>,
    abort: AbortHandle,
}

enum Finished {
    Settled,
    Obsolete,
    Retry(Duration),
}

impl Core {
    /// Owned by Core::run. Dropping the worker aborts its children; rows
    /// already name their partial files, including across a process restart.
    pub(crate) async fn run_media_downloads(&self) {
        let mut tasks = JoinSet::new();
        let mut active = HashMap::<Id, Active>::with_capacity(PARALLEL);
        let mut deferred = HashMap::<String, Option<Instant>>::new();
        let mut owner: Option<Arc<Net>> = None;
        let mut swept = false;
        // One payer of owed final-byte reads per session (delivery.md D13),
        // cancelled as its session ends.
        let (mut payer, mut new_payer) = (None::<AbortHandle>, false);
        let dir = Arc::new(self.media_cache_dir());
        loop {
            if self.inner.erasure.paused() {
                break;
            }
            let wake = self.inner.cache_wake.notified();
            let now = Instant::now();
            deferred.retain(|_, at| at.is_none_or(|at| at > now));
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
                        deferred.clear();
                        swept = false;
                        new_payer = true;
                    }
                    let enabled = self.downloads_enabled(session);
                    let now_ms = unix_millis();
                    for job in active.values() {
                        if !enabled
                            || !session.owns_active_net(&job.net)
                            || !incoming::applicable(session.store.conn(), &job.file, now_ms)?
                        {
                            job.abort.abort();
                        }
                    }
                    let mut excluded: Vec<_> = active
                        .values()
                        .filter_map(|job| job.file.transfer_id.as_deref())
                        .collect();
                    let mut again = files::collect(session, &dir, &excluded)?;
                    if !swept {
                        swept = files::sweep(session, &dir, &excluded)?;
                        again |= !swept;
                    }
                    let mut work = Vec::new();
                    if enabled && active.len() < PARALLEL {
                        excluded.extend(deferred.keys().map(String::as_str));
                        let candidates = incoming::due(
                            session.store.conn(),
                            now_ms,
                            &excluded,
                            PARALLEL - active.len(),
                        )?;
                        if !candidates.is_empty() {
                            let me = session.identity;
                            work = session
                                .store
                                .tx(|tx| files::bind_due(tx, candidates, &dir, &me))?;
                            // Told before the lock goes, in commit order:
                            // no later commit's snapshot can come first.
                            for (_, event) in &mut work {
                                if let Some(event) = event.take() {
                                    self.emit(event);
                                    self.inner.cache_settled.notify_waiters();
                                }
                            }
                        }
                    }
                    Ok(Some((Arc::clone(&session.net), work, again)))
                })
                .await;
            let again = match scan {
                Ok(Some((net, work, again))) => {
                    if std::mem::take(&mut new_payer) {
                        let (core, transport) = (self.clone(), Arc::clone(&net));
                        if let Some(old) = payer.take() {
                            old.abort();
                        }
                        payer = Some(tasks.spawn(async move {
                            core.pay_receipts(&transport).await;
                            Finished::Settled
                        }));
                    }
                    for (file, _) in work {
                        let file = Arc::new(file);
                        let selected = Arc::clone(&file);
                        let transport = Arc::clone(&net);
                        let core = self.clone();
                        let download_dir = Arc::clone(&dir);
                        let abort = tasks.spawn(async move {
                            core.download_cached(&transport, &selected, &download_dir)
                                .await
                        });
                        active.insert(
                            abort.id(),
                            Active {
                                net: Arc::clone(&net),
                                file,
                                abort,
                            },
                        );
                    }
                    again
                }
                Ok(None) | Err(Failure::State) => {
                    for job in active.values() {
                        job.abort.abort();
                    }
                    if let Some(old) = payer.take() {
                        old.abort();
                    }
                    owner = None;
                    false
                }
                Err(_) => true,
            };
            let retry_at = deferred.values().copied().flatten().min();
            tokio::select! {
                biased;
                () = self.inner.erasure.wait_paused() => break,
                result = tasks.join_next_with_id(), if !tasks.is_empty() => {
                    match result {
                        Some(Ok((id, finished))) => {
                            let job = active.remove(&id);
                            match finished {
                                Finished::Retry(delay) => {
                                    if let Some(job) = job
                                        && owner.as_ref().is_some_and(|net| Arc::ptr_eq(net, &job.net))
                                        && let Some(transfer) = job.file.transfer_id.as_ref()
                                    {
                                        deferred.insert(transfer.clone(), Instant::now().checked_add(delay));
                                    }
                                }
                                Finished::Obsolete => swept = false,
                                Finished::Settled => (),
                            }
                        }
                        Some(Err(error)) => {
                            active.remove(&error.id());
                            swept = false;
                        }
                        None => (),
                    }
                }
                () = wake => {}
                () = tokio::time::sleep_until(retry_at.unwrap_or(now)), if retry_at.is_some() => {}
                () = tokio::time::sleep(RETRY), if again => {}
            }
        }
        tasks.shutdown().await;
    }

    fn downloads_enabled(&self, session: &Session) -> bool {
        session.agent.is_none() && session.net.registered() && self.media_known()
    }

    async fn download_cached(&self, net: &Net, file: &File, dir: &Path) -> Finished {
        let Some((transfer, path)) = file.transfer_id.as_deref().zip(file.path.as_deref()) else {
            return Finished::Retry(RETRY);
        };
        let ready = self
            .with_session(|session| {
                let conn = session.store.conn();
                if !self.downloads_enabled(session)
                    || !session.owns_active_net(net)
                    || !incoming::applicable(conn, file, unix_millis())?
                {
                    return Ok(None);
                }
                if !owned_path(dir, transfer, path) {
                    return Err(Failure::Store);
                }
                let group = chats::by_id(conn, &file.chat_id)?.and_then(|chat| chat.group_id);
                let host = address_host(&file.blob.blob_id);
                if host.is_none() || group.as_deref().and_then(address_host) != host {
                    return Ok(Some(Err(BlobError::Gone)));
                }
                let prepared = match files::prepare(path) {
                    Ok(prepared) => prepared,
                    Err(error) => return Ok(Some(Err(error))),
                };
                // A transfer that began token-only resumes token-only
                // (E12). Without the feature it goes on as an ordinary
                // signed read, which counts itself, so nothing more is
                // owed; a whole part is checked on disk and keeps it.
                let token_only =
                    matches!(prepared, files::Prepared::Partial) && stored::resumes(conn, file)?;
                if token_only
                    && cfg!(not(feature = "progressive-video"))
                    && !files::part_complete(path, &file.blob)
                {
                    session.store.tx(|tx| stored::forget(tx, file))?;
                }
                Ok(Some(Ok((prepared, token_only))))
            })
            .await;
        // Registered before any network I/O: a Play now joins this job, or
        // this job is the row's one progressive writer.
        #[cfg(feature = "progressive-video")]
        let job = self.inner.playback.start(
            net,
            file,
            matches!(ready, Ok(Some(Ok((files::Prepared::Partial, true))))),
        );
        let result = match ready {
            Ok(Some(Ok((files::Prepared::Partial, _)))) => {
                #[cfg(feature = "progressive-video")]
                if let Some(playback) = job.transfer() {
                    return self
                        .progressive_cached(net, file, dir, path, playback)
                        .await;
                }
                download::fetch(
                    net,
                    &Auth::Device,
                    &file.blob,
                    Sink::File(path),
                    &|done, total| {
                        self.emit(Event::Progress {
                            transfer_id: transfer.to_owned(),
                            done,
                            total,
                        });
                    },
                )
                .await
            }
            Ok(Some(Ok((files::Prepared::Complete, _)))) => files::recover(path, &file.blob).await,
            Ok(Some(Err(error))) => Err(error),
            Ok(None) | Err(Failure::State) => return Finished::Obsolete,
            Err(_) => return Finished::Retry(RETRY),
        };
        let result = match result {
            Ok(()) => files::persist(path).await,
            error => error,
        };
        self.settle_download(net, file, dir, result, &|| false)
            .await
    }

    /// Settle the exact bound transfer. `tampered` is asked under the
    /// session lock, in the settling transaction: a copy a local reread
    /// found tampered is failed and discarded whatever the writer's own
    /// result, never cached or retried, and its receipt never payable.
    async fn settle_download(
        &self,
        net: &Net,
        file: &File,
        dir: &Path,
        result: Result<(), BlobError>,
        tampered: &(dyn Fn() -> bool + Sync),
    ) -> Finished {
        let Some((transfer, path)) = file.transfer_id.as_deref().zip(file.path.as_deref()) else {
            return Finished::Retry(RETRY);
        };
        let (state, wanted, finished) = match result {
            Ok(()) => (AttachmentState::Cached, Some(0), Finished::Settled),
            Err(BlobError::Gone) => (AttachmentState::Gone, Some(0), Finished::Settled),
            Err(BlobError::Tampered) => (AttachmentState::Failed, Some(0), Finished::Settled),
            Err(error) => (
                AttachmentState::Remote,
                None,
                Finished::Retry(retry_delay(error)),
            ),
        };
        let settled = self
            .with_session(|session| {
                if !self.downloads_enabled(session) || !session.owns_active_net(net) {
                    return Ok(None);
                }
                if !owned_path(dir, transfer, path) {
                    return Err(Failure::Store);
                }
                let me = session.identity;
                let event = session.store.tx(|tx| {
                    if !incoming::applicable(tx, file, unix_millis())? {
                        return Ok(None);
                    }
                    let (state, wanted) = if tampered() {
                        (AttachmentState::Failed, Some(0))
                    } else {
                        (state, wanted)
                    };
                    if matches!(state, AttachmentState::Gone | AttachmentState::Failed)
                        && !files::discard(path)
                    {
                        return Err(StoreError::Db);
                    }
                    if !incoming::set_state(tx, file, state, wanted)? {
                        return Ok(None);
                    }
                    // Payable in the same commit as the copy, or dropped.
                    stored::settle(tx, file, state)?;
                    if state == AttachmentState::Cached {
                        crate::document::verify_cached(tx, file)?;
                    }
                    let event = cache_event(tx, file.chat_id.clone(), &file.message_id, &me)?;
                    Ok(Some((event, state)))
                })?;
                let Some((event, state)) = event else {
                    return Ok(None);
                };
                // Told before the lock goes, in commit order: a policy change
                // committed next cannot be overtaken by this older snapshot.
                self.emit(event);
                self.inner.cache_settled.notify_waiters();
                Ok(Some(state))
            })
            .await;
        match settled {
            // A tamper found meanwhile settles the copy failed, not retried.
            Ok(Some(AttachmentState::Failed)) => Finished::Settled,
            Ok(Some(_)) => finished,
            Ok(None) | Err(Failure::State) => Finished::Obsolete,
            Err(_) => Finished::Retry(RETRY),
        }
    }
}

fn retry_delay(error: BlobError) -> Duration {
    match error {
        BlobError::Refused {
            retry_after: Some(seconds),
            ..
        } => Duration::from_secs(seconds.max(1)),
        _ => RETRY,
    }
}
