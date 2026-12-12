//! Erase only this installation, and only through its explicit host
//! action. Access loss never calls this path (ARCHITECTURE.md D5;
//! docs/guidelines/envelopes.md E2/E3 and app.md F3).

use super::changes::{EraseDevice, StartOver};
use crate::engine::{Core, Loaded};
use crate::secrets::SecretError;
use crate::store::Store;

impl Core {
    pub async fn erase_device(&self) -> EraseDevice {
        match self.erase(false).await {
            StartOver::Done => EraseDevice::Done,
            StartOver::Locked => EraseDevice::Locked,
            StartOver::Published | StartOver::Failed => EraseDevice::Failed,
        }
    }

    /// Erases this installation only while its account is unconfirmed. A
    /// publish in flight holds the publication lock, so its result is read
    /// before anything is removed.
    pub async fn start_over(&self) -> StartOver {
        self.erase(true).await
    }

    async fn erase(&self, unpublished_only: bool) -> StartOver {
        let core = self.clone();
        let result = tokio::spawn(async move { core.erase_inner(unpublished_only).await })
            .await
            .unwrap_or(StartOver::Failed);
        self.deliver_call_notifications();
        result
    }

    async fn erase_inner(&self, unpublished_only: bool) -> StartOver {
        let _change = self.inner.device_change.lock().await;
        let mut link = self.inner.joining.exclusive().await;
        let mut publication = self.inner.publication.lock().await;
        let _history = self.inner.history_turn.lock().await;
        let _pause = self.inner.erasure.pause();
        let _flush = self.inner.flush_lock.lock().await;
        let _media = self.inner.erasure.media_files.write().await;
        let (mut session, loaded) = self.session().await;
        match loaded {
            Loaded::Locked => return StartOver::Locked,
            // In particular, never discard the marked SQLCipher journal.
            Loaded::Unavailable => return StartOver::Failed,
            _ => (),
        }
        if unpublished_only {
            match session.as_ref().map(|open| open.account()) {
                Some(Ok(account)) if account.device_id.is_some() => return StartOver::Published,
                Some(Err(_)) => return StartOver::Failed,
                _ => (),
            }
        }
        // Only now may erasure proceed: a refused Start over keeps previews.
        #[cfg(feature = "private-link-previews")]
        self.inner.previews.clear();
        let Ok(writer) = session.writer() else {
            return StartOver::Failed;
        };
        match self.forget_account_keys().await {
            Ok(()) => (),
            Err(SecretError::Locked) => return StartOver::Locked,
            Err(SecretError::Unavailable) => return StartOver::Failed,
        }
        if let Some(mut old) = session.take() {
            old.net.set_access_lost(true);
            if let Ok(dismissals) = old.save(|tx| crate::notify::CallNotice::clear_pending(tx)) {
                let notices = self.project_call_notices(&old, dismissals);
                self.queue_call_notifications(&old, notices);
            }
        }
        self.inner.joining.discard().await;
        *link = None;
        *publication = None;
        // With the key deleted, even a cleanup failure cannot reopen the
        // store. Keep all writers excluded until every cleanup has been tried.
        let intakes = self.inner.intakes.clear();
        let store = Store::remove(&self.db_path(), &writer);
        let history = crate::history::clear_staged(&self.inner.settings.data_dir);
        let media =
            self.remove_media_files()
                .and(crate::account_erase::remove_legacy_backup_spool(
                    &self.inner.settings.data_dir,
                ));
        let signup = self.persist_signup_choice(session.guard(), None);
        self.account_erased().await;
        if intakes.is_ok() && store.is_ok() && history.is_ok() && media.is_ok() && signup.is_ok() {
            StartOver::Done
        } else {
            StartOver::Failed
        }
    }
}

#[cfg(test)]
#[path = "start_over_tests.rs"]
mod tests;
