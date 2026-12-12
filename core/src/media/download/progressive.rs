//! The progressive writer of a Play's row: sequential exact group reads
//! with the group's token, each checked against its commitment and every
//! tag before its bytes join the owned part and the verified prefix grows;
//! then the exact length and whole digest of the part as read back from
//! disk, a durable rename and task 18's settlement, which
//! makes the transfer's receipt payable (receipts.rs). A transfer that
//! began token-only resumes token-only after a retry or a restart; a local
//! reread that finds the copy tampered fails and discards it
//! (docs/guidelines/envelopes.md E2, E12; delivery.md D11–D13).

use std::path::Path;

use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, SeekFrom};
use zeroize::Zeroizing;

use super::{Finished, files};
use crate::blob::padme::sealed_len;
use crate::blob::segments::{Commitments, GROUP_BYTES, Stream, group_range};
use crate::blob::{Auth, BlobError, segment_read};
use crate::engine::Core;
use crate::media::progressive::{End, Transfer, codecs};
use crate::outcome::Event;
use crate::session::{Failure, Net};
use crate::store::attachments::incoming::File;
use crate::store::attachments::progressive as stored;
use crate::store::chats;

enum Fetched {
    Done,
    /// No token, or no exact range: finish as task 18 does.
    Ordinary,
    Failed(BlobError),
}

enum Stop {
    Ordinary,
    Failed(BlobError),
}

impl From<BlobError> for Stop {
    fn from(error: BlobError) -> Self {
        Self::Failed(error)
    }
}

impl From<std::io::Error> for Stop {
    fn from(error: std::io::Error) -> Self {
        Self::Failed(error.into())
    }
}

impl Core {
    pub(super) async fn progressive_cached(
        &self,
        net: &Net,
        file: &File,
        dir: &Path,
        path: &Path,
        transfer: &Transfer,
    ) -> Finished {
        let result = match self.fetch_progressive(net, file, path, transfer).await {
            Fetched::Done => Ok(()),
            Fetched::Ordinary => {
                // The playback retires first; the row then finishes as task
                // 18 does, resuming from the verified part, if it still may.
                transfer.end(End::Failed);
                match self.signed_fallback(net, file, path, transfer).await {
                    Some(result) => result,
                    None => return Finished::Obsolete,
                }
            }
            Fetched::Failed(error) => Err(error),
        };
        let result = match result {
            Ok(()) => files::persist(path).await,
            error => error,
        };
        match &result {
            Err(BlobError::Tampered) => transfer.tampered(),
            Err(_) => transfer.end(End::Failed),
            Ok(()) => (),
        }
        let tampered = || transfer.is_tampered();
        let finished = self
            .settle_download(net, file, dir, result, &tampered)
            .await;
        if matches!(finished, Finished::Settled) {
            // A failure ended it already; a cached copy is now its source.
            transfer.end(End::Complete);
        }
        finished
    }

    pub(super) fn progress_of(&self, file: &File, done: u64, total: u64) {
        if let Some(transfer_id) = &file.transfer_id {
            self.emit(Event::Progress {
                transfer_id: transfer_id.clone(),
                done,
                total,
            });
        }
    }

    async fn fetch_progressive(
        &self,
        net: &Net,
        file: &File,
        path: &Path,
        transfer: &Transfer,
    ) -> Fetched {
        let total = sealed_len(file.blob.plain_len);
        let ready = self
            .with_session(|session| {
                let conn = session.store.conn();
                let Some(commitments) = stored::commitments(conn, file)?
                    .and_then(|bytes| Commitments::from_stored(bytes, total))
                else {
                    return Ok(None);
                };
                let chat = chats::by_id(conn, &file.chat_id)?.ok_or(Failure::State)?;
                let group = session
                    .mls
                    .load_group(&chat.mls_group_id)?
                    .filter(|group| group.is_active());
                let (Some(group_id), Some(group)) = (chat.group_id, group) else {
                    return Ok(None);
                };
                let auth = Auth::Token {
                    token: session.mls.token(&group)?,
                    group_id,
                };
                // Persisted before any read: this transfer resumes
                // token-only after a retry or a restart, and owes its
                // receipt once it settles cached, a crash between the
                // rename and that commit included.
                if !session.store.tx(|tx| stored::begin(tx, file))? {
                    return Err(Failure::State);
                }
                Ok(Some((commitments, auth)))
            })
            .await;
        let (commitments, auth) = match ready {
            Ok(Some(ready)) => ready,
            Ok(None) => return Fetched::Ordinary,
            // The row is no longer this transfer's: settling finds it so.
            Err(Failure::State) => return Fetched::Failed(BlobError::Interrupted),
            Err(error) => return Fetched::Failed(error.into()),
        };
        match self
            .write_groups(net, file, path, transfer, (&commitments, &auth))
            .await
        {
            Ok(()) => Fetched::Done,
            Err(Stop::Ordinary) => Fetched::Ordinary,
            Err(Stop::Failed(error)) => Fetched::Failed(error),
        }
    }

    /// Verify what an earlier run left from byte zero, then fetch the rest
    /// one exact group at a time; rename only after the whole digest.
    async fn write_groups(
        &self,
        net: &Net,
        file: &File,
        path: &Path,
        transfer: &Transfer,
        (commitments, auth): (&Commitments, &Auth),
    ) -> Result<(), Stop> {
        let total = commitments.total();
        let key = Zeroizing::new(file.blob.key);
        let part = files::part_path(path);
        let mut handle = tokio::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&part)
            .await?;
        let held = handle.metadata().await?.len();
        let mut buffer = Vec::with_capacity(GROUP_BYTES as usize);
        let mut stream = None;
        let (mut next, mut verified) = (0, 0);
        // A saved length proves nothing: every kept group is checked again.
        while let Some((start, end)) = group_range(total, next).filter(|&(_, end)| end <= held) {
            buffer.resize((end - start) as usize, 0);
            if handle.read_exact(&mut buffer).await.is_err()
                || check(
                    &key,
                    commitments,
                    file,
                    &mut stream,
                    next,
                    &buffer,
                    transfer,
                )
                .is_err()
            {
                break;
            }
            (next, verified) = (next + 1, end);
            transfer.verified(end);
        }
        handle.set_len(verified).await?;
        handle.seek(SeekFrom::Start(verified)).await?;
        for group in next..commitments.count() {
            let (start, end) = group_range(total, group).ok_or(BlobError::Tampered)?;
            let range = (start, end, total);
            match segment_read::group(net, auth, &file.blob.blob_id, range, &mut buffer).await {
                Ok(()) => (),
                Err(BlobError::Refused {
                    status: 200 | 401 | 403,
                    ..
                }) => return Err(Stop::Ordinary),
                Err(error) => return Err(error.into()),
            }
            check(
                &key,
                commitments,
                file,
                &mut stream,
                group,
                &buffer,
                transfer,
            )?;
            // A local reread found what this transfer wrote tampered.
            if transfer.is_tampered() {
                return Err(BlobError::Tampered.into());
            }
            handle.write_all(&buffer).await?;
            handle.flush().await?;
            transfer.verified(end);
            self.progress_of(file, end, total);
        }
        handle.sync_all().await?;
        // What is published is what is on disk: its exact length and whole
        // digest, read back through the owned handle, not what was received.
        on_disk(&mut handle, total, file.blob.digest, &mut buffer).await?;
        drop(handle);
        if transfer.is_tampered() {
            return Err(BlobError::Tampered.into());
        }
        tokio::fs::rename(&part, path).await?;
        Ok(())
    }
}

/// The part holds exactly `total` sealed bytes whose digest is `want`.
async fn on_disk(
    handle: &mut tokio::fs::File,
    total: u64,
    want: Option<[u8; 32]>,
    buffer: &mut Vec<u8>,
) -> Result<(), BlobError> {
    if handle.metadata().await?.len() != total {
        return Err(BlobError::Tampered);
    }
    handle.seek(SeekFrom::Start(0)).await?;
    buffer.resize(
        usize::try_from(GROUP_BYTES.min(total)).map_err(|_| BlobError::Io)?,
        0,
    );
    let (mut whole, mut left) = (Sha256::new(), total);
    while left > 0 {
        let count = usize::try_from(left.min(buffer.len() as u64)).map_err(|_| BlobError::Io)?;
        handle.read_exact(&mut buffer[..count]).await?;
        whole.update(&buffer[..count]);
        left -= count as u64;
    }
    let got: [u8; 32] = whole.finalize().into();
    match want {
        Some(want) if bool::from(got.ct_eq(&want)) => Ok(()),
        _ => Err(BlobError::Tampered),
    }
}

/// Check one whole group against its commitment and tags. Group 0 also
/// yields the stream nonce and the MP4 opening's codecs; its plaintext is
/// wiped once read.
fn check(
    key: &[u8; 32],
    commitments: &Commitments,
    file: &File,
    stream: &mut Option<Stream>,
    group: u64,
    bytes: &[u8],
    transfer: &Transfer,
) -> Result<(), BlobError> {
    if let Some(stream) = stream {
        return stream.group(group, bytes, |_, _| Ok(()));
    }
    if group != 0 {
        return Err(BlobError::Tampered);
    }
    let mut opening = Zeroizing::new(Vec::new());
    let first = Stream::first(
        key,
        commitments.clone(),
        file.blob.plain_len,
        bytes,
        |_, plain| {
            opening.extend_from_slice(plain);
            Ok(())
        },
    )?;
    transfer.checked(codecs(&opening));
    *stream = Some(first);
    Ok(())
}
