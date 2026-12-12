//! Mailbox authentication, the process-local wait cursor, the consumer
//! whose send receipts it hands out, and the one attachment text it keeps
//! for paging (ARCHITECTURE.md §6; docs/guidelines/agents.md A3, A4, A12;
//! docs/guidelines/app.md F3).

use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use flare_core::Core;
use flare_core::agents::host::{HostCursor, HostError, HostRead, STDIO_CONSUMER};
use serde_json::Value;
use tokio::sync::{Mutex, OwnedMutexGuard, watch};
use tokio::time::{Instant, timeout_at};

use super::files::FilesRoot;
use super::text_slot::TextSlots;
use super::wrap;

const STARTUP_WAIT: Duration = Duration::from_secs(5);

pub struct Host {
    pub core: Core,
    pub changes: watch::Receiver<()>,
    cursor: Arc<Mutex<Option<HostCursor>>>,
    /// The operator's root for host paths, over stdio only; none answers
    /// `files_off` (A11).
    files: Option<Arc<FilesRoot>>,
    /// Whose send receipts these are: stdio's, or one OAuth token family's.
    consumer: String,
    /// Over stdio a written response has reached the harness's pipe, so its
    /// receipts are spent then; over HTTP only the next wait's checkpoint
    /// spends them.
    spend_on_commit: bool,
    /// The one attachment text kept for paging, and the offsets issued.
    pub(super) text: TextSlots,
}

impl Host {
    /// The stdio host: its receipts are spent once a response is written.
    pub async fn new(core: Core, changes: watch::Receiver<()>) -> Self {
        let cursor = core.host_cursor().await.ok();
        let mut host = Self::with_cursor(core, changes, cursor, STDIO_CONSUMER.into());
        host.spend_on_commit = true;
        host
    }

    /// One HTTP token family's host: its receipts are spent by a checkpoint.
    pub(crate) fn with_cursor(
        core: Core,
        changes: watch::Receiver<()>,
        cursor: Option<HostCursor>,
        consumer: String,
    ) -> Self {
        Self {
            core,
            changes,
            cursor: Arc::new(Mutex::new(cursor)),
            files: None,
            consumer,
            spend_on_commit: false,
            text: TextSlots::default(),
        }
    }

    pub(super) fn consumer(&self) -> &str {
        &self.consumer
    }

    /// Over stdio: the root for every call.
    pub(crate) fn with_files(self, files: Option<Arc<FilesRoot>>) -> Self {
        Self { files, ..self }
    }

    pub(super) fn files(&self) -> Option<Arc<FilesRoot>> {
        self.files.clone()
    }

    pub(crate) fn forget_text(&self) {
        self.text.forget();
    }

    /// The host may act; a revoked, expired or unavailable one forgets any
    /// attachment text it kept.
    pub async fn preflight(&self, changes: &mut watch::Receiver<()>) -> HostRead<()> {
        let ready = self.ready(changes).await;
        if ready.is_err() {
            self.forget_text();
        }
        ready
    }

    async fn ready(&self, changes: &mut watch::Receiver<()>) -> HostRead<()> {
        let deadline = Instant::now() + STARTUP_WAIT;
        loop {
            // Subscribe before testing the state, so an opening or refusal
            // cannot happen between the check and the wait and be lost.
            changes.borrow_and_update();
            match self.core.host_preflight().await {
                Err(HostError::Unavailable) if Instant::now() < deadline => {
                    if matches!(timeout_at(deadline, changes.changed()).await, Ok(Err(_))) {
                        return Err(HostError::Unavailable);
                    }
                }
                other => return other,
            }
        }
    }

    /// `spent`: the checkpoint of a page this consumer received. Receipts
    /// up to it are deleted, and any it did not receive (a response lost on
    /// the way) come again; a client dedupes them by `send_id`.
    pub async fn wait(
        &self,
        seconds: u32,
        spent: Option<i64>,
        changes: &mut watch::Receiver<()>,
    ) -> HostRead<(Value, Option<Advance>)> {
        let deadline = Instant::now() + Duration::from_secs(u64::from(seconds));
        let Ok(mut current) = timeout_at(deadline, Arc::clone(&self.cursor).lock_owned()).await
        else {
            self.core.host_preflight().await?;
            // A different wait still owns the position. Do not expose
            // its not-yet-delivered read cursor.
            return Ok((wrap::page(Vec::new(), None)?, None));
        };
        if let Some(through) = spent {
            self.core.host_receipts_seen(&self.consumer, through).await;
            if let Some(at) = current.as_mut() {
                at.receipt = at.receipt.min(through);
            }
        }
        loop {
            changes.borrow_and_update();
            let since = (*current).ok_or(HostError::Unavailable)?;
            let (page, next) = self.core.host_new_since(since, &self.consumer).await?;
            if !page.is_empty() {
                let output = checkpoint(wrap::page(page, Some(next.message))?, next.receipt);
                let core = self.core.clone();
                let spend = self.spend_on_commit.then(|| self.consumer.clone());
                return Ok((
                    output,
                    Some(Advance {
                        current,
                        next,
                        core,
                        spend,
                    }),
                ));
            }
            // A page may contain only discarded entries (e.g. our own
            // sends). Advancing them cannot lose an event for the harness.
            *current = Some(next);
            if Instant::now() >= deadline {
                let page = wrap::page(Vec::new(), Some(next.message))?;
                return Ok((checkpoint(page, next.receipt), None));
            }
            if matches!(timeout_at(deadline, changes.changed()).await, Ok(Err(_))) {
                return Err(HostError::Unavailable);
            }
        }
    }
}

/// Releasing a cancelled or failed response does not consume its notifications.
pub struct Advance {
    current: OwnedMutexGuard<Option<HostCursor>>,
    next: HostCursor,
    core: Core,
    /// The consumer whose receipts a stdio commit spends; none over HTTP.
    spend: Option<String>,
}

/// The store writes that keep handed engagement events and send receipts
/// from being handed out again; the transport awaits them after the response.
pub type Seen = std::pin::Pin<Box<dyn Future<Output = ()> + Send>>;

impl Advance {
    /// Consumes the notifications; the returned write, when there is one,
    /// must finish before the next request is read or the process exits.
    /// Over HTTP receipts stay kept until the consumer's next checkpoint.
    pub fn commit(mut self) -> Option<Seen> {
        let next = self.next;
        let engagements = self
            .current
            .is_none_or(|at| at.engagement < next.engagement);
        let receipts = self
            .spend
            .take()
            .filter(|_| self.current.is_none_or(|at| at.receipt < next.receipt));
        *self.current = Some(next);
        let core = self.core.clone();
        (engagements || receipts.is_some()).then(|| {
            Box::pin(async move {
                if engagements {
                    core.host_engagements_seen(next.engagement).await;
                }
                if let Some(consumer) = receipts {
                    core.host_receipts_seen(&consumer, next.receipt).await;
                }
            }) as Seen
        })
    }
}

/// The receipt position a page reports, for the next wait's `checkpoint`.
fn checkpoint(mut page: Value, receipt: i64) -> Value {
    if let Some(page) = page.as_object_mut() {
        let token = URL_SAFE_NO_PAD.encode(receipt.to_be_bytes());
        page.insert("checkpoint".into(), Value::String(token));
    }
    page
}

/// A checkpoint as a page gave it; anything else is no checkpoint.
pub(super) fn parse_checkpoint(token: &str) -> Option<i64> {
    let bytes: [u8; 8] = URL_SAFE_NO_PAD.decode(token).ok()?.try_into().ok()?;
    Some(i64::from_be_bytes(bytes)).filter(|receipt| *receipt >= 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_checkpoint_reads_back_only_as_a_page_gave_it() {
        let page = checkpoint(serde_json::json!({"messages":[]}), 41);
        let token = page["checkpoint"].as_str().unwrap_or_default();
        assert_eq!(parse_checkpoint(token), Some(41));
        for forged in ["", "x", "AAAAAAAAAAAAAAAAAAAA", "_____________w"] {
            assert_eq!(parse_checkpoint(forged), None, "{forged}");
        }
    }
}
