//! Durable upload checkpoints and their owners (delivery.md D12, E2).

use std::path::Path;
use std::sync::Arc;

use super::{fill_checked, reserve};
use crate::blob::crypto::Sealed;
use crate::blob::{Auth, BlobError, BlobRef, Source, Upload};
use crate::clock::{unix_millis, unix_seconds};
use crate::engine::Core;
use crate::net::NetError;
use crate::session::{Failure, Net, Session};
use crate::store::{attachments::outgoing, chats, uploads};

impl Core {
    /// Upload a caller-owned ciphertext file, keeping its transfer id and
    /// reservation in the encrypted store until the cell finishes it.
    pub async fn upload_sealed(
        &self,
        chat_id: &str,
        transfer_id: &str,
        staged: &Path,
        sealed: &Sealed,
    ) -> Upload {
        let result = self
            .upload(transfer_id, Some((chat_id, staged, sealed)), None)
            .await;
        Self::upload_outcome(transfer_id, result)
    }

    /// Resume an earlier transfer; the cell, not the local store, holds the
    /// offset. The caller still owns the staged file.
    pub async fn resume_upload(&self, transfer_id: &str) -> Upload {
        Self::upload_outcome(transfer_id, self.upload(transfer_id, None, None).await)
    }

    fn upload_outcome(transfer_id: &str, result: Result<BlobRef, BlobError>) -> Upload {
        let transfer_id = transfer_id.to_owned();
        match result {
            Ok(blob) => Upload::Done { transfer_id, blob },
            Err(BlobError::Interrupted | BlobError::Unreachable) => {
                Upload::Interrupted { transfer_id }
            }
            Err(BlobError::Gone) => Upload::Gone { transfer_id },
            Err(_) => Upload::Failed { transfer_id },
        }
    }

    /// Keep the completed reservation until its attachment and outbox commit.
    pub(crate) async fn upload_attachment(
        &self,
        net: &Net,
        pending: &outgoing::Pending,
    ) -> Result<BlobRef, BlobError> {
        self.upload(
            &pending.transfer_id,
            Some((&pending.chat_id, &pending.staged, &pending.sealed)),
            Some((net, pending)),
        )
        .await
    }

    fn check_blob_owner(
        &self,
        session: &Session,
        net: &Net,
        pending: Option<&outgoing::Pending>,
    ) -> Result<(), Failure> {
        if !session.owns_active_net(net) {
            return Err(NetError::AccessPaused.into());
        }
        if let Some(pending) = pending
            && (!self.media_known()
                || !outgoing::applicable(session.store.conn(), pending, unix_millis())?)
        {
            return Err(NetError::AccessPaused.into());
        }
        Ok(())
    }

    async fn upload(
        &self,
        transfer_id: &str,
        start: Option<(&str, &Path, &Sealed)>,
        attachment: Option<(&Net, &outgoing::Pending)>,
    ) -> Result<BlobRef, BlobError> {
        let net = self
            .with_session(|session| {
                if let Some((net, pending)) = attachment {
                    self.check_blob_owner(session, net, Some(pending))?;
                }
                Ok(Arc::clone(&session.net))
            })
            .await?;
        let _permit = net
            .claim_upload(transfer_id)
            .ok_or(BlobError::Interrupted)?;
        let pending = attachment.map(|(_, pending)| pending);
        let mut row = self
            .with_session(|session| {
                self.check_blob_owner(session, &net, pending)?;
                let conn = session.store.conn();
                if pending.is_some()
                    && let Some(row) = uploads::get(conn, transfer_id)?
                {
                    return Ok(row);
                }
                if let Some((chat_id, staged, sealed)) = start {
                    let path = std::path::absolute(staged).map_err(|_| Failure::Store)?;
                    uploads::insert(conn, transfer_id, chat_id, &path, sealed, unix_seconds())?;
                }
                uploads::get(conn, transfer_id)?.ok_or(Failure::State)
            })
            .await?;
        let result = self.upload_row(&net, transfer_id, &mut row, pending).await;
        if pending.is_none() && matches!(result, Ok(_) | Err(BlobError::Gone)) {
            self.with_session(|session| {
                self.check_blob_owner(session, &net, None)?;
                Ok(uploads::remove(session.store.conn(), transfer_id)?)
            })
            .await?;
        }
        Ok(BlobRef {
            blob_id: result?,
            key: row.sealed.key,
            digest: Some(row.sealed.digest),
            plain_len: row.sealed.plain_len,
        })
    }

    async fn upload_row(
        &self,
        net: &Net,
        transfer_id: &str,
        row: &mut uploads::Row,
        pending: Option<&outgoing::Pending>,
    ) -> Result<String, BlobError> {
        let reservation = match row.reservation.take() {
            Some(reserved) => reserved,
            None => {
                let auth = self
                    .with_session(|session| {
                        self.check_blob_owner(session, net, pending)?;
                        let chat = chats::by_id(session.store.conn(), &row.chat_id)?
                            .ok_or(Failure::State)?;
                        let group_id = chat.group_id.ok_or(Failure::State)?;
                        let group = session
                            .mls
                            .load_group(&chat.mls_group_id)?
                            .ok_or(Failure::State)?;
                        Ok(Auth::Token {
                            token: session.mls.token(&group)?,
                            group_id,
                        })
                    })
                    .await?;
                let stored = reserve(net, &auth, row.sealed.sealed_len).await?;
                self.with_session(|session| {
                    self.check_blob_owner(session, net, pending)?;
                    uploads::reserved(
                        session.store.conn(),
                        transfer_id,
                        &stored.upload_id,
                        &stored.blob_id,
                    )?;
                    Ok(())
                })
                .await?;
                stored
            }
        };
        fill_checked(
            net,
            &reservation,
            Source::File(&row.path),
            row.sealed.sealed_len,
            &|done, total| {
                self.progress(transfer_id, done, total);
            },
            || async {
                if pending.is_some() {
                    self.with_session(|session| self.check_blob_owner(session, net, pending))
                        .await?;
                }
                Ok(())
            },
            pending.is_none(),
        )
        .await?;
        Ok(reservation.blob_id)
    }
}
