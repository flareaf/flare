//! Revalidation distinguishes a refused device signature from a refused
//! unsigned challenge. Used only against the authenticated account home
//! (docs/guidelines/keys.md K1; ARCHITECTURE.md D5/D14).
//! Unsigned signup discovery uses a separate response-size fence (F7).

use super::{Client, NetError, REQUEST, Reply, Signer, read};
use crate::codec::unb64url;
use reqwest::{Method, Response, StatusCode};
use std::time::Duration;

impl NetError {
    pub(crate) fn signature_refused(&self) -> bool {
        self.status() == Some(401) && self.code() == Some("signature")
    }
}

impl Client {
    /// Read a small public description, without downloading an error body.
    pub(crate) async fn get_bounded_json<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        deadline: Duration,
        limit: usize,
    ) -> Result<T, NetError> {
        let mut response = self
            .request(Method::GET, path)
            .timeout(deadline)
            .send()
            .await
            .map_err(|_| NetError::Unreachable)?;
        if response.status() != StatusCode::OK
            || response.content_length().is_some_and(|n| n > limit as u64)
        {
            return Err(NetError::Unexpected);
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| NetError::Unreachable)? {
            if chunk.len() > limit - body.len() {
                return Err(NetError::Unexpected);
            }
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&body).map_err(|_| NetError::Unexpected)
    }

    /// Uses a dedicated client. A refused unsigned challenge is not a
    /// refused device. Retry one cell signature refusal with another nonce
    /// so a correctable nonce failure cannot pause the account.
    pub(crate) async fn signed_fresh(
        &self,
        signer: &Signer<'_>,
        method: Method,
        path: &str,
    ) -> Result<Reply, NetError> {
        self.probe_fresh(signer, method, path, read).await
    }

    /// A successful access probe proves the signature at its headers. Do
    /// not buffer a mailbox's ciphertext merely to confirm access.
    pub(crate) async fn signed_fresh_status(
        &self,
        signer: &Signer<'_>,
        path: &str,
    ) -> Result<(), NetError> {
        self.probe_fresh(signer, Method::GET, path, async |response: Response| {
            if response.status().is_success() {
                Ok(())
            } else {
                read(response).await.map(|_| ())
            }
        })
        .await
    }

    async fn probe_fresh<T>(
        &self,
        signer: &Signer<'_>,
        method: Method,
        path: &str,
        parse: impl AsyncFn(Response) -> Result<T, NetError>,
    ) -> Result<T, NetError> {
        let mut previous = None;
        loop {
            let challenge = self.challenge().await.map_err(|error| {
                if error.status() == Some(401) {
                    NetError::Unexpected
                } else {
                    error
                }
            })?;
            let nonce = challenge.nonce;
            if unb64url(&nonce).is_none_or(|decoded| decoded.len() != 32)
                || previous.as_ref() == Some(&nonce)
                || challenge
                    .expires_at
                    .as_deref()
                    .and_then(crate::clock::rfc3339)
                    .is_none_or(|end| end <= self.cell_now())
            {
                return Err(NetError::Unexpected);
            }
            let request = self
                .signed_request(signer, &method, path, None, None, &nonce)?
                .timeout(REQUEST);
            let response = request.send().await.map_err(|_| NetError::Unreachable)?;
            self.observe(response.headers());
            let result = parse(response).await;
            if previous.is_none() && result.as_ref().is_err_and(NetError::signature_refused) {
                previous = Some(nonce);
            } else {
                return result;
            }
        }
    }
}
