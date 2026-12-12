//! The account's own read of a chat's blob, as the app asks it: verified
//! ciphertext left at a destination (docs/guidelines/delivery.md D11–D13;
//! docs/guidelines/envelopes.md E2).

use std::path::Path;
use std::sync::Arc;

use super::fetch;
use crate::blob::{Auth, BlobError, BlobRef, Download, Sink};
use crate::engine::Core;
use crate::session::Failure;
use crate::store::chats;

impl Core {
    /// Read a chat's blob as this device, leaving verified ciphertext at
    /// `dest`. Call the blob opener separately to recover plaintext.
    pub async fn download_blob(
        &self,
        chat_id: &str,
        transfer_id: &str,
        blob: &BlobRef,
        dest: &Path,
    ) -> Download {
        let net = self
            .with_session(|session| {
                chats::by_id(session.store.conn(), chat_id)?.ok_or(Failure::State)?;
                Ok(Arc::clone(&session.net))
            })
            .await;
        let Ok(net) = net else {
            return Download::Failed;
        };
        let result = fetch(
            &net,
            &Auth::Device,
            blob,
            Sink::File(dest),
            &|done, total| {
                self.progress(transfer_id, done, total);
            },
        )
        .await;
        match result {
            Ok(()) => Download::Done {
                transfer_id: transfer_id.to_owned(),
            },
            Err(BlobError::Interrupted | BlobError::Unreachable) => Download::Interrupted {
                transfer_id: transfer_id.to_owned(),
            },
            Err(BlobError::Gone) => Download::Gone,
            Err(BlobError::Tampered) => Download::Tampered,
            Err(_) => Download::Failed,
        }
    }
}
