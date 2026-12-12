//! Exact bounded reads of one committed group with the group's token, and
//! the one signed read of a stream's final byte that a completed
//! progressive download owes its relay (docs/guidelines/delivery.md
//! D12–D13; docs/guidelines/envelopes.md E12). Neither waits on a peer
//! without a deadline: not for its headers, nor between body bytes.

use std::time::Duration;

use reqwest::Response;
use reqwest::header::{CONTENT_LENGTH, CONTENT_RANGE};
#[cfg(feature = "progressive-video")]
use zeroize::Zeroizing;

#[cfg(feature = "progressive-video")]
use super::Auth;
#[cfg(feature = "progressive-video")]
use super::download::bearer_request;
use super::{BlobError, route};
#[cfg(feature = "progressive-video")]
use crate::codec::b64url;
use crate::session::Net;

/// A read whose headers or next body bytes take this long is interrupted
/// (D12); its caller resumes it later.
const STALL: Duration = Duration::from_secs(60);

/// Read sealed bytes `start..end` with the group's token into `out`,
/// which holds exactly them on success. A token read never counts toward
/// the blob's end (D13). An answer that is not exactly that range is
/// refused, a whole body included: it is never taken for the group.
#[cfg(feature = "progressive-video")]
pub(crate) async fn group(
    net: &Net,
    auth: &Auth,
    blob_id: &str,
    (start, end, total): (u64, u64, u64),
    out: &mut Vec<u8>,
) -> Result<(), BlobError> {
    let Auth::Token { token, group_id } = auth else {
        return Err(BlobError::Store);
    };
    if start >= end || end > total {
        return Err(BlobError::Tampered);
    }
    let path = route("/v1/blobs", blob_id)?;
    let bearer = Zeroizing::new(b64url(token));
    let range = ("range", format!("bytes={start}-{}", end - 1));
    let answer = answered(
        STALL,
        bearer_request(net, &path, &bearer, group_id, Some(range)),
    )
    .await?;
    receive(answer, (start, end - 1, total), out).await
}

/// The signed read of the final ciphertext byte: the device's read is
/// counted only once the relay hands that byte over (D13). Call it only
/// after the whole verified copy is durable. `proceed` is asked just
/// before each send, with its nonce in hand: `Ok(false)` once it declines,
/// with nothing sent since.
pub(crate) async fn final_byte<F: Future<Output = bool>>(
    net: &Net,
    blob_id: &str,
    total: u64,
    proceed: impl FnMut() -> F,
) -> Result<bool, BlobError> {
    let last = total.checked_sub(1).ok_or(BlobError::Tampered)?;
    let path = route("/v1/blobs", blob_id)?;
    let range = [("range", format!("bytes={last}-{last}"))];
    let Some(answer) = answered(STALL, net.signed_get_checked(&path, &range, proceed)).await?
    else {
        return Ok(false);
    };
    let mut byte = Vec::with_capacity(1);
    receive(answer, (last, last, total), &mut byte).await?;
    Ok(true)
}

/// The answer's headers within `deadline`, or an interrupted read. The
/// request goes with the caller: dropping it, or its task, cancels it.
async fn answered<T, E>(
    deadline: Duration,
    request: impl Future<Output = Result<T, E>>,
) -> Result<T, BlobError>
where
    BlobError: From<E>,
{
    match tokio::time::timeout(deadline, request).await {
        Ok(answer) => Ok(answer?),
        Err(_) => Err(BlobError::Interrupted),
    }
}

/// Take exactly `first..=last` of `total` from a 206 answer.
async fn receive(
    mut answer: Response,
    (first, last, total): (u64, u64, u64),
    out: &mut Vec<u8>,
) -> Result<(), BlobError> {
    let status = answer.status().as_u16();
    if status != 206 {
        return Err(match status {
            416 => BlobError::Tampered,
            status => BlobError::Refused {
                status,
                code: None,
                retry_after: None,
            },
        });
    }
    let want = last - first + 1;
    let header = |name| {
        let mut values = answer.headers().get_all(name).iter();
        let value = values.next().and_then(|value| value.to_str().ok());
        if values.next().is_some() { None } else { value }
    };
    let range = format!("bytes {first}-{last}/{total}");
    if header(CONTENT_RANGE) != Some(range.as_str())
        || header(CONTENT_LENGTH).is_some_and(|length| length != want.to_string())
    {
        return Err(BlobError::Tampered);
    }
    out.clear();
    out.reserve_exact(usize::try_from(want).map_err(|_| BlobError::Tampered)?);
    loop {
        let chunk = match tokio::time::timeout(STALL, answer.chunk()).await {
            Ok(Ok(Some(chunk))) => chunk,
            Ok(Ok(None)) => break,
            Ok(Err(_)) | Err(_) => return Err(BlobError::Interrupted),
        };
        if chunk.len() as u64 > want - out.len() as u64 {
            return Err(BlobError::Tampered);
        }
        out.extend_from_slice(&chunk);
    }
    if out.len() as u64 != want {
        return Err(BlobError::Interrupted);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    use super::{BlobError, answered};

    /// D12: a peer that takes the request and never answers it holds no
    /// read past the deadline.
    #[tokio::test]
    async fn a_peer_that_never_sends_headers_times_out() -> Result<(), std::io::Error> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let silent = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            let mut request = [0; 1024];
            let read = socket.read(&mut request).await?;
            // Hold the connection open and answer nothing.
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok::<_, std::io::Error>((read, socket))
        });
        let client = reqwest::Client::new();
        let url = format!("http://{address}/v1/blobs/x");
        let request = async {
            client
                .get(url)
                .send()
                .await
                .map_err(|_| BlobError::Unreachable)
        };
        let result = answered(Duration::from_millis(300), request).await;
        assert!(matches!(result, Err(BlobError::Interrupted)));
        silent.abort();
        Ok(())
    }
}
