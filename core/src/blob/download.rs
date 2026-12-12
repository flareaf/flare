//! Download blobs to resumable ciphertext files or authenticated plaintext in
//! memory. Only a device's signature counts as a read (docs/guidelines/delivery.md
//! D11–D13, D21; docs/guidelines/envelopes.md E2; frontend tasks 05 and 12).

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use futures_util::future::BoxFuture;
use reqwest::Response;
use reqwest::header::CONTENT_RANGE;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::fs::{File, OpenOptions};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt, SeekFrom};
use zeroize::Zeroizing;

use super::{Auth, BlobError, BlobRef, MIB, Sink, crypto, padme, route};
use crate::codec::b64url;
use crate::session::Net;

pub(crate) async fn fetch(
    net: &Net,
    auth: &Auth,
    blob: &BlobRef,
    sink: Sink<'_>,
    progress: &(dyn Fn(u64, u64) + Sync),
) -> Result<(), BlobError> {
    tokio::select! {
        biased;
        () = net.suspended() => Err(BlobError::Interrupted),
        result = fetch_with(Reader::Account(net, auth, None), blob, sink, progress) => result,
    }
}

/// A signed send's last check, asked with its nonce in hand (D13).
pub(crate) type Proceed<'a> = &'a (dyn Fn() -> BoxFuture<'a, bool> + Sync);

/// As `fetch` with the device's signature, asking `proceed` just before
/// each send: once it declines, nothing more is sent and the read ends
/// interrupted.
#[cfg(feature = "progressive-video")]
pub(crate) async fn fetch_checked<'a>(
    net: &'a Net,
    blob: &BlobRef,
    sink: Sink<'_>,
    progress: &(dyn Fn(u64, u64) + Sync),
    proceed: Proceed<'a>,
) -> Result<(), BlobError> {
    static DEVICE: Auth = Auth::Device;
    let reader = Reader::Account(net, &DEVICE, Some(proceed));
    tokio::select! {
        biased;
        () = net.suspended() => Err(BlobError::Interrupted),
        result = fetch_with(reader, blob, sink, progress) => result,
    }
}

#[derive(Clone, Copy)]
enum Reader<'a> {
    Account(&'a Net, &'a Auth, Option<Proceed<'a>>),
}

async fn fetch_with(
    reader: Reader<'_>,
    blob: &BlobRef,
    sink: Sink<'_>,
    progress: &(dyn Fn(u64, u64) + Sync),
) -> Result<(), BlobError> {
    let (dest, beat) = match sink {
        Sink::Bytes(dest) => return to_bytes(reader, blob, dest, progress).await,
        Sink::File(dest) => (dest, None),
        Sink::Watched(dest, beat) => (dest, Some(beat)),
    };
    let part = part_path(dest);
    match to_part(reader, blob, &part, progress, beat).await {
        Ok(total) => {
            std::fs::rename(&part, dest)?;
            progress(total, total);
            Ok(())
        }
        Err(
            error
            @ (BlobError::Gone | BlobError::Tampered | BlobError::Refused { status: 416, .. }),
        ) => {
            match std::fs::remove_file(&part) {
                Ok(()) => (),
                Err(error) if error.kind() == ErrorKind::NotFound => (),
                Err(error) => return Err(error.into()),
            }
            Err(error)
        }
        Err(error) => Err(error),
    }
}

fn part_path(dest: &Path) -> PathBuf {
    let mut part = dest.as_os_str().to_owned();
    part.push(".part");
    PathBuf::from(part)
}

async fn request(reader: Reader<'_>, id: &str, offset: u64) -> Result<Response, BlobError> {
    let range = (offset != 0).then(|| ("range", format!("bytes={offset}-")));
    let Reader::Account(net, auth, proceed) = reader;
    let path = route("/v1/blobs", id)?;
    match auth {
        Auth::Device => match proceed {
            None => Ok(net.signed_get(&path, range.as_slice()).await?),
            Some(proceed) => net
                .signed_get_checked(&path, range.as_slice(), proceed)
                .await?
                .ok_or(BlobError::Interrupted),
        },
        Auth::Token { token, group_id } => {
            let bearer = Zeroizing::new(b64url(token));
            bearer_request(net, &path, &bearer, group_id, range).await
        }
        Auth::Agent { group_id } => {
            let bearer = net.agent_token().ok_or(BlobError::Store)?;
            bearer_request(net, &path, bearer, group_id, range).await
        }
    }
}

pub(super) async fn bearer_request(
    net: &Net,
    path: &str,
    bearer: &str,
    group_id: &str,
    range: Option<(&'static str, String)>,
) -> Result<Response, BlobError> {
    let mut headers = [
        ("flare-group", group_id.to_owned()),
        ("range", String::new()),
    ];
    let count = if let Some(range) = range {
        headers[1] = range;
        2
    } else {
        1
    };
    Ok(net.bearer_response(path, bearer, &headers[..count]).await?)
}

/// Returns how many bytes of the existing file are part of this response.
fn resume_at(answer: &Response, held: u64, total: u64) -> Result<u64, BlobError> {
    let range = answer
        .headers()
        .get(CONTENT_RANGE)
        .and_then(|value| value.to_str().ok());
    let status = answer.status().as_u16();
    match status {
        200 => Ok(0),
        206 if held > 0 && held < total => {
            let expected = format!("bytes {held}-{}/{total}", total - 1);
            if range == Some(expected.as_str()) {
                Ok(held)
            } else {
                Err(BlobError::Tampered)
            }
        }
        416 if held == total && range == Some(format!("bytes */{total}").as_str()) => Ok(held),
        206 | 416 => Err(BlobError::Tampered),
        _ => Err(BlobError::Refused {
            status,
            code: None,
            retry_after: None,
        }),
    }
}

async fn to_bytes(
    reader: Reader<'_>,
    blob: &BlobRef,
    dest: &mut Vec<u8>,
    progress: &(dyn Fn(u64, u64) + Sync),
) -> Result<(), BlobError> {
    // Reuse the destination's allocation without exposing partial data, even
    // if the download is cancelled.
    let mut sealed = std::mem::take(dest);
    sealed.clear();
    let total = padme::sealed_len(blob.plain_len);
    if total == 0 {
        return Err(BlobError::Tampered);
    }
    let mut answer = request(reader, &blob.blob_id, 0).await?;
    resume_at(&answer, 0, total)?;
    sealed
        .try_reserve_exact(usize::try_from(total).map_err(|_| BlobError::Io)?)
        .map_err(|_| BlobError::Io)?;
    let mut digest = blob.digest.as_ref().map(|_| Sha256::new());
    progress(0, total);
    receive(
        &mut sealed,
        &mut answer,
        0,
        total,
        digest.as_mut(),
        progress,
    )
    .await?;
    verify_digest(blob, digest)?;
    *dest = open_memory(blob, &sealed)?;
    progress(total, total);
    Ok(())
}

fn open_memory(blob: &BlobRef, sealed: &[u8]) -> Result<Vec<u8>, BlobError> {
    let mut plain = Zeroizing::new(crypto::open_bytes(sealed, &blob.key)?);
    // Different plaintext lengths can share a Padmé bucket.
    if plain.len() as u64 != blob.plain_len {
        return Err(BlobError::Tampered);
    }
    Ok(std::mem::take(&mut *plain))
}

async fn to_part(
    reader: Reader<'_>,
    blob: &BlobRef,
    part: &Path,
    progress: &(dyn Fn(u64, u64) + Sync),
    beat: Option<&super::stall::Beat>,
) -> Result<u64, BlobError> {
    let total = padme::sealed_len(blob.plain_len);
    if total == 0 {
        return Err(BlobError::Tampered);
    }
    let (mut file, held) = match OpenOptions::new().read(true).write(true).open(part).await {
        Ok(file) => {
            let len = file.metadata().await?.len();
            (Some(file), len)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => (None, 0),
        Err(error) => return Err(error.into()),
    };
    // A crash after the last byte and before the rename: the cell may have
    // ended the blob once it counted that read (D13). Ask it nothing.
    if held == total
        && let Some(file) = file.as_mut()
    {
        return finish_held(file, blob, total).await;
    }
    let mut answer = request(reader, &blob.blob_id, held).await?;
    let from = resume_at(&answer, held, total)?;
    let mut file = match file {
        Some(file) => file,
        // A cancelled async open can still create a file after the worker
        // has joined and this profile has been erased.
        None => File::from_std(std::fs::File::create(part)?),
    };
    let mut digest = blob.digest.as_ref().map(|_| Sha256::new());
    if from == 0 {
        if held != 0 {
            file.set_len(0).await?;
        }
    } else if let Some(digest) = &mut digest {
        hash_prefix(&mut file, digest, from).await?;
    } else {
        file.seek(SeekFrom::Start(from)).await?;
    }
    if from < total {
        progress(from, total);
        receive(
            &mut super::stall::Ticking::new(&mut file, beat),
            &mut answer,
            from,
            total,
            digest.as_mut(),
            progress,
        )
        .await?;
    }
    verify_digest(blob, digest)?;
    Ok(total)
}

/// The checks a download runs after its last byte, on a part that already
/// holds the whole stream.
async fn finish_held(file: &mut File, blob: &BlobRef, total: u64) -> Result<u64, BlobError> {
    let mut digest = blob.digest.as_ref().map(|_| Sha256::new());
    if let Some(digest) = &mut digest {
        hash_prefix(file, digest, total).await?;
    }
    verify_digest(blob, digest)?;
    Ok(total)
}

fn verify_digest(blob: &BlobRef, digest: Option<Sha256>) -> Result<(), BlobError> {
    if let (Some(want), Some(digest)) = (&blob.digest, digest) {
        let got: [u8; 32] = digest.finalize().into();
        if !bool::from(got.ct_eq(want)) {
            return Err(BlobError::Tampered);
        }
    }
    Ok(())
}

async fn hash_prefix(
    file: &mut File,
    digest: &mut Sha256,
    mut remaining: u64,
) -> Result<(), BlobError> {
    let mut buffer = vec![0; remaining.min(64 * 1024) as usize];
    while remaining > 0 {
        let count = remaining.min(buffer.len() as u64) as usize;
        file.read_exact(&mut buffer[..count]).await?;
        digest.update(&buffer[..count]);
        remaining -= count as u64;
    }
    Ok(())
}

async fn receive(
    sink: &mut (impl AsyncWrite + Unpin),
    answer: &mut Response,
    mut done: u64,
    total: u64,
    mut digest: Option<&mut Sha256>,
    progress: &(dyn Fn(u64, u64) + Sync),
) -> Result<(), BlobError> {
    let mut next = (done / MIB + 1).saturating_mul(MIB);
    loop {
        let bytes = match answer.chunk().await {
            Ok(Some(bytes)) => bytes,
            Ok(None) => break,
            Err(_) => {
                sink.flush().await?;
                return Err(BlobError::Interrupted);
            }
        };
        let count = bytes.len() as u64;
        if count > total - done {
            return Err(BlobError::Tampered);
        }
        sink.write_all(&bytes).await?;
        if let Some(digest) = digest.as_deref_mut() {
            digest.update(&bytes);
        }
        done += count;
        while done >= next && next < total {
            progress(next, total);
            next = next.saturating_add(MIB);
        }
    }
    sink.flush().await?;
    if done != total {
        return Err(BlobError::Interrupted);
    }
    Ok(())
}

// The account's own blob read, as the app asks it.
mod core_api;
#[cfg(test)]
mod tests;
