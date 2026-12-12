//! An abandoned draft drops its bytes immediately and retains only the upload
//! capability to cancel unfinished staging (docs/guidelines/delivery.md D12;
//! envelopes.md E2).

use std::sync::Arc;
use std::time::Duration;

use super::{RETRY, retry_delay};
use crate::blob::BlobError;
use crate::clock::unix_seconds;
use crate::engine::Core;
use crate::session::Failure;
use crate::store::host_files;

const CANCEL_TURN: Duration = Duration::from_secs(3);

impl Core {
    pub(super) async fn cancel_one_host_upload(&self) -> Result<bool, Failure> {
        let now = unix_seconds();
        let Some(((upload_id, expires_at), net)) = self
            .with_session(|session| {
                Ok(host_files::cancel_due(session.store.conn(), now)?
                    .map(|row| (row, Arc::clone(&session.net))))
            })
            .await?
        else {
            return Ok(false);
        };
        let delay = if expires_at <= now || crate::link::address_host(&upload_id).is_none() {
            None
        } else {
            let path = format!("/v1/uploads/{upload_id}");
            match tokio::time::timeout(CANCEL_TURN, net.cancel_host_upload(&path)).await {
                Ok(Ok(reply)) if reply.status == 204 => None,
                Ok(Err(error)) => retry_delay(&BlobError::from(error)),
                _ => Some(RETRY),
            }
        };
        self.with_session(|session| {
            if Arc::ptr_eq(&session.net, &net) {
                let retry_at =
                    delay.map(|delay| unix_seconds().saturating_add(delay).min(expires_at));
                host_files::settle_cancel(session.store.conn(), &upload_id, retry_at)?;
            }
            Ok(())
        })
        .await?;
        Ok(true)
    }
}
