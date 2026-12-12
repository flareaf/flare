//! Reserve a blob and continue where its cell stopped, including after a
//! restart (docs/guidelines/delivery.md D11–D13; frontend task 05).

mod tasks;

use std::path::Path;
use std::time::Duration;

use reqwest::Method;
use serde::Deserialize;
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};
use zeroize::Zeroizing;

use super::{Auth, BlobError, MIB, Source, route};
use crate::codec::b64url;
use crate::net::{Body, NetError, Reply};
use crate::session::Net;

const OFFSET: &str = "upload-offset";
const COMPLETE: &str = "upload-complete";

#[derive(Deserialize)]
pub(crate) struct Reserved {
    pub upload_id: String,
    pub blob_id: String,
}

pub(crate) async fn reserve(
    net: &Net,
    auth: &Auth,
    sealed_len: u64,
) -> Result<Reserved, BlobError> {
    reserve_signed(net, auth, sealed_len)
        .await
        .map_err(BlobError::from)
}

/// Reserve with a scoped bearer, preserving the cell's Retry-After.
pub(crate) async fn reserve_signed(
    net: &Net,
    auth: &Auth,
    sealed_len: u64,
) -> Result<Reserved, NetError> {
    let unauthorized = || NetError::Refused {
        status: 401,
        code: None,
        retry_after: None,
    };
    let encoded;
    let (bearer, group_id) = match auth {
        Auth::Token { token, group_id } => {
            encoded = Zeroizing::new(b64url(token));
            (encoded.as_str(), group_id)
        }
        Auth::Agent { group_id } => (net.agent_token().ok_or_else(unauthorized)?, group_id),
        Auth::Device => return Err(unauthorized()),
    };
    let reply = net
        .bearer(Method::POST, "/v1/blobs", bearer, None, &{
            let [length, complete] = reservation_headers(sealed_len);
            [("flare-group", group_id.clone()), length, complete]
        })
        .await?;
    reservation(reply)
}

pub(crate) fn reservation_headers(sealed_len: u64) -> [(&'static str, String); 2] {
    [
        ("upload-length", sealed_len.to_string()),
        (COMPLETE, "?0".to_owned()),
    ]
}

pub(crate) fn reservation(reply: Reply) -> Result<Reserved, NetError> {
    if reply.status != 201 {
        return Err(unexpected(&reply));
    }
    reply.json().map_err(|_| unexpected(&reply))
}

#[derive(Debug, PartialEq, Eq)]
enum Piece {
    Reread,
    Wait(u64),
    Resume,
    Gone,
    Failed,
}

fn piece_refusal(error: &NetError) -> Piece {
    match error.status() {
        Some(409) if error.is(409, "offset_mismatch") => Piece::Reread,
        Some(429) => Piece::Wait(error.retry_after().unwrap_or(1)),
        Some(408 | 503) => Piece::Resume,
        Some(422) if error.code() == Some("piece_ended_early") => Piece::Resume,
        Some(404 | 410) => Piece::Gone,
        _ => Piece::Failed,
    }
}

fn unexpected(reply: &Reply) -> NetError {
    NetError::Refused {
        status: reply.status,
        code: None,
        retry_after: None,
    }
}

fn offset(reply: &Reply) -> Result<u64, BlobError> {
    if reply.status != 204 {
        return Err(unexpected(reply).into());
    }
    reply
        .headers
        .get(OFFSET)
        .and_then(|value| value.to_str().ok()?.trim().parse().ok())
        .ok_or_else(|| unexpected(reply).into())
}

async fn wait_for_piece(waits: &mut u8, seconds: u64) -> Result<(), BlobError> {
    if *waits == 3 {
        return Err(BlobError::Interrupted);
    }
    *waits += 1;
    tokio::time::sleep(Duration::from_secs(seconds)).await;
    Ok(())
}

async fn head(net: &Net, path: &str, total: u64, wait: bool) -> Result<(u64, bool), BlobError> {
    let mut waits = 0;
    let reply = loop {
        match net.upload_request(Method::HEAD, path, None, &[]).await {
            Ok(reply) => break reply,
            Err(error) => match piece_refusal(&error) {
                Piece::Wait(seconds) if wait => wait_for_piece(&mut waits, seconds).await?,
                Piece::Resume => return Err(BlobError::Interrupted),
                _ => return Err(error.into()),
            },
        }
    };
    let done = offset(&reply)?;
    match reply.headers.get(COMPLETE).map(|value| value.as_bytes()) {
        Some(b"?0") if done <= total => Ok((done, false)),
        Some(b"?1") if done == total => Ok((done, true)),
        _ => Err(unexpected(&reply).into()),
    }
}

async fn read_piece(
    source: &Path,
    reader: &mut Option<(File, u64)>,
    at: u64,
    len: u64,
) -> Result<Vec<u8>, BlobError> {
    if len == 0 {
        return Ok(Vec::new());
    }
    let (file, cursor) = match reader {
        Some(open) => open,
        slot => slot.insert((File::open(source).await?, 0)),
    };
    if *cursor != at {
        file.seek(SeekFrom::Start(at)).await?;
    }
    let mut bytes = vec![0; len as usize];
    file.read_exact(&mut bytes).await?;
    *cursor = at + len;
    Ok(bytes)
}

pub(crate) async fn fill(
    net: &Net,
    reserved: &Reserved,
    source: Source<'_>,
    sealed_len: u64,
    progress: &(dyn Fn(u64, u64) + Sync),
) -> Result<(), BlobError> {
    fill_checked(
        net,
        reserved,
        source,
        sealed_len,
        progress,
        || async { Ok(()) },
        true,
    )
    .await
}

/// A host supplies a scoped check before any upload I/O and each piece.
/// It schedules throttled uploads separately so a Retry-After cannot block other drafts.
pub(crate) async fn fill_checked<F: Future<Output = Result<(), BlobError>>>(
    net: &Net,
    reserved: &Reserved,
    source: Source<'_>,
    sealed_len: u64,
    progress: &(dyn Fn(u64, u64) + Sync),
    check: impl Fn() -> F,
    wait: bool,
) -> Result<(), BlobError> {
    fill_pieces(net, reserved, source, sealed_len, progress, check, wait).await
}

async fn fill_pieces<F: Future<Output = Result<(), BlobError>>>(
    net: &Net,
    reserved: &Reserved,
    source: Source<'_>,
    sealed_len: u64,
    progress: &(dyn Fn(u64, u64) + Sync),
    check: impl Fn() -> F,
    wait: bool,
) -> Result<(), BlobError> {
    if let Source::Bytes(bytes) = source
        && bytes.len() as u64 != sealed_len
    {
        return Err(BlobError::Tampered);
    }
    let path = route("/v1/uploads", &reserved.upload_id)?;
    check().await?;
    let (mut done, mut complete) = head(net, &path, sealed_len, wait).await?;
    let mut reader = None;
    let mut reread = false;
    let mut waits = 0;
    if done < sealed_len {
        progress(done, sealed_len);
    }
    while !complete {
        if net.access_lost() {
            return Err(BlobError::Interrupted);
        }
        check().await?;
        // The final bytes may be on the cell but not yet handed to its
        // backend. HEAD then asks us to finish with an empty PATCH (D12).
        let len = MIB.min(sealed_len - done);
        let next = done + len;
        let bytes = match source {
            Source::File(file) => read_piece(file, &mut reader, done, len).await?,
            Source::Bytes(bytes) => bytes[done as usize..next as usize].to_vec(),
        };
        let headers = [
            (OFFSET, done.to_string()),
            (
                COMPLETE,
                if next == sealed_len { "?1" } else { "?0" }.to_owned(),
            ),
        ];
        let body = Body {
            bytes,
            media_type: "application/partial-upload",
        };
        match net
            .upload_request(Method::PATCH, &path, Some(body), &headers)
            .await
        {
            Ok(reply) if offset(&reply)? == next => {
                done = next;
                complete = done == sealed_len;
                reread = false;
                waits = 0;
                if !complete {
                    progress(done, sealed_len);
                }
            }
            Ok(reply) => return Err(unexpected(&reply).into()),
            Err(error) => match piece_refusal(&error) {
                Piece::Reread if !reread => {
                    reread = true;
                    waits = 0;
                    check().await?;
                    let (at, whole) = head(net, &path, sealed_len, wait).await?;
                    if at != done && at < sealed_len {
                        progress(at, sealed_len);
                    }
                    (done, complete) = (at, whole);
                }
                Piece::Wait(seconds) if wait => wait_for_piece(&mut waits, seconds).await?,
                Piece::Reread | Piece::Resume => return Err(BlobError::Interrupted),
                Piece::Gone => return Err(BlobError::Gone),
                Piece::Wait(_) | Piece::Failed => return Err(error.into()),
            },
        }
    }
    progress(sealed_len, sealed_len);
    Ok(())
}

#[cfg(test)]
mod tests;
