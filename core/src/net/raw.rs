//! Request bodies and streamed replies for resumable uploads and ranges
//! (docs/guidelines/delivery.md D12; docs/guidelines/keys.md K1;
//! draft-ietf-httpbis-resumable-upload).

use reqwest::header::{CONTENT_TYPE, RANGE};
use reqwest::{Method, RequestBuilder, Response, StatusCode};

use super::{Body, Client, NetError, REQUEST, Reply, Signer, read_reply, refusal};

type Headers<'a> = &'a [(&'static str, String)];

impl Client {
    /// Continue an upload with the opaque id the cell issued at reservation.
    pub async fn unsigned(
        &self,
        method: Method,
        path: &str,
        body: Option<Body<'_>>,
        headers: Headers<'_>,
    ) -> Result<Reply, NetError> {
        let response = self.upload_response(method, path, body, headers).await?;
        // 408 from a piece is an actual refusal that can leave bytes stored.
        read_reply(response).await
    }

    async fn upload_response(
        &self,
        method: Method,
        path: &str,
        body: Option<Body<'_>>,
        headers: Headers<'_>,
    ) -> Result<Response, NetError> {
        let patch = method == Method::PATCH;
        let mut request = with_headers(self.request(method, path), headers);
        // The cell times the progress of a piece, not the whole request.
        if !patch {
            request = request.timeout(REQUEST);
        }
        if let Some(body) = body {
            request = request
                .header(CONTENT_TYPE, body.media_type)
                .body(body.bytes);
        }
        let response = request.send().await.map_err(|_| NetError::Unreachable)?;
        self.observe(response.headers());
        Ok(response)
    }

    /// Read a bearer-authorized body without buffering it or timing its reads.
    pub async fn bearer_response(
        &self,
        path: &str,
        token: &str,
        headers: Headers<'_>,
    ) -> Result<Response, NetError> {
        let request = with_headers(self.request(Method::GET, path).bearer_auth(token), headers);
        let response = request.send().await.map_err(|_| NetError::Unreachable)?;
        self.observe(response.headers());
        streamed(response, headers)
    }

    /// Read the mailbox or a blob without buffering it or timing its reads.
    pub async fn signed_get(
        &self,
        signer: &Signer<'_>,
        path: &str,
        headers: Headers<'_>,
    ) -> Result<Response, NetError> {
        self.signed_get_checked(signer, path, headers, || async { true })
            .await?
            .ok_or(NetError::Unexpected)
    }

    /// As `signed_get`, asking `proceed` with each nonce in hand, just
    /// before each send (a 401's retry included). `None` once it declines:
    /// nothing is sent after that, and the unused nonce is kept.
    pub async fn signed_get_checked<F: Future<Output = bool>>(
        &self,
        signer: &Signer<'_>,
        path: &str,
        headers: Headers<'_>,
        mut proceed: impl FnMut() -> F,
    ) -> Result<Option<Response>, NetError> {
        let mut may_retry = true;
        loop {
            let (nonce, cached) = self.take_nonce().await?;
            if !proceed().await {
                if let Ok(mut kept) = self.nonce.lock() {
                    kept.get_or_insert(nonce);
                }
                return Ok(None);
            }
            let request = self.signed_request(signer, &Method::GET, path, None, None, &nonce)?;
            let response = with_headers(request, headers)
                .send()
                .await
                .map_err(|_| NetError::Unreachable)?;
            let moved = self.observe(response.headers());
            self.keep_nonce(response.headers());
            if may_retry && (cached || moved) && response.status() == StatusCode::UNAUTHORIZED {
                may_retry = false;
            } else {
                return streamed(response, headers).map(Some);
            }
        }
    }
}

fn with_headers(mut request: RequestBuilder, headers: Headers<'_>) -> RequestBuilder {
    for (name, value) in headers {
        request = request.header(*name, value);
    }
    request
}

fn streamed(response: Response, headers: Headers<'_>) -> Result<Response, NetError> {
    let status = response.status();
    // A ranged reader needs the length in Content-Range on 416 to tell
    // whether the partial file is already whole (RFC 9110 §15.5.17).
    if status.is_success()
        || (status == StatusCode::RANGE_NOT_SATISFIABLE
            && headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case(RANGE.as_str())))
    {
        Ok(response)
    } else {
        // These requests have no body deadline: inspect refusal headers only.
        Err(refusal::refused(status.as_u16(), response.headers(), &[]))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use ed25519_dalek::SigningKey;

    use super::{Client, NetError, Signer};
    use crate::net::CellAddr;

    /// D13: a read its caller withdraws with the nonce in hand sends
    /// nothing, and the unused nonce stays for the next request.
    #[tokio::test]
    async fn a_withdrawn_signed_get_sends_nothing_and_keeps_its_nonce() -> Result<(), NetError> {
        // Nothing listens here: a sent request could only fail.
        let client = Client::new(CellAddr {
            host: "127.0.0.1:9".into(),
            base: "http://127.0.0.1:9".into(),
        })?;
        if let Ok(mut nonce) = client.nonce.lock() {
            *nonce = Some("n1".into());
        }
        let key = SigningKey::from_bytes(&[7; 32]);
        let signer = Signer {
            key: &key,
            keyid: "device",
        };
        let asked = Cell::new(0);
        let read = client
            .signed_get_checked(&signer, "/v1/blobs/x", &[], || async {
                asked.set(asked.get() + 1);
                false
            })
            .await?;
        assert!(read.is_none());
        assert_eq!(asked.get(), 1);
        let kept = client.nonce.lock().ok().and_then(|nonce| nonce.clone());
        assert_eq!(kept.as_deref(), Some("n1"));
        // Allowed, the same read is sent.
        let sent = client
            .signed_get_checked(&signer, "/v1/blobs/x", &[], || async { true })
            .await;
        assert!(matches!(sent, Err(NetError::Unreachable)));
        Ok(())
    }
}
