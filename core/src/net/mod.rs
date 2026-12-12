//! The cell client: every request to the account's own cell, signed by the
//! device key over a nonce the cell gave out, or carrying a bearer the cell
//! checks (ARCHITECTURE.md §5, D14; docs/guidelines/keys.md K1;
//! docs/guidelines/app.md F3). A device talks to its own cell only, which
//! forwards what belongs to another (C7). Refusals keep their status, code
//! and wait: outcomes are mapped by operation, status and code, never by a
//! problem's text (F3).

pub mod app_metadata;
pub(crate) mod engagements;
pub(crate) mod handles;
pub mod mailbox;
mod probe;
mod raw;
mod refusal;

use std::sync::Mutex;
use std::time::Duration;

use ed25519_dalek::SigningKey;
use reqwest::header::{CONTENT_TYPE, DATE, HOST, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Method, Response, StatusCode};
use serde::Deserialize;

use crate::clock::{self, Skew};
use crate::signing;

const NONCE: &str = "flare-nonce";
const CONNECT: Duration = Duration::from_secs(10);
/// A request is answered within 30 seconds or the cell refuses it (408).
const REQUEST: Duration = Duration::from_secs(40);

/// Where a cell is: the host it signs and checks signatures as, and the
/// base URL that reaches it, which differs from `https://<host>` only for a
/// cell on this machine or behind a test proxy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CellAddr {
    pub host: String,
    pub base: String,
}

impl CellAddr {
    pub fn https(host: &str) -> CellAddr {
        CellAddr {
            host: host.to_owned(),
            base: format!("https://{host}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NetError {
    /// No answer: no connection, a timeout, a connection lost mid-answer.
    Unreachable,
    /// No further account traffic until explicit access revalidation.
    AccessPaused,
    /// The cell answered with this refusal.
    Refused {
        status: u16,
        code: Option<String>,
        retry_after: Option<u64>,
    },
    /// The cell answered success with a body that is not what the
    /// operation documents.
    Unexpected,
}

impl NetError {
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Refused { status, .. } => Some(*status),
            _ => None,
        }
    }

    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Refused { code, .. } => code.as_deref(),
            _ => None,
        }
    }

    pub fn retry_after(&self) -> Option<u64> {
        match self {
            Self::Refused { retry_after, .. } => *retry_after,
            _ => None,
        }
    }

    /// An older cell or a proxy may give a status without a code.
    pub fn is(&self, status: u16, code: &str) -> bool {
        self.status() == Some(status) && self.code().is_none_or(|have| have == code)
    }
}

/// A successful answer.
pub struct Reply {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn json<T: for<'de> Deserialize<'de>>(&self) -> Result<T, NetError> {
        serde_json::from_slice(&self.body).map_err(|_| NetError::Unexpected)
    }
}

/// Who signs: the device key, and the id the cell knows it by (or the key
/// itself in base64url while it registers).
pub struct Signer<'a> {
    pub key: &'a SigningKey,
    pub keyid: &'a str,
}

/// A request body and its media type.
pub struct Body<'a> {
    pub bytes: Vec<u8>,
    pub media_type: &'a str,
}

impl Body<'_> {
    pub fn json(value: &impl serde::Serialize) -> Result<Body<'static>, NetError> {
        Ok(Body {
            bytes: serde_json::to_vec(value).map_err(|_| NetError::Unexpected)?,
            media_type: "application/json",
        })
    }
}

pub struct Client {
    http: reqwest::Client,
    cell: CellAddr,
    skew: Skew,
    /// The next nonce the cell gave this device (K1): used once.
    nonce: Mutex<Option<String>>,
}

#[derive(Deserialize)]
struct Challenge {
    nonce: String,
    expires_at: Option<String>,
}

impl Client {
    pub fn new(cell: CellAddr) -> Result<Client, NetError> {
        let http = reqwest::Client::builder()
            .connect_timeout(CONNECT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| NetError::Unreachable)?;
        Ok(Client {
            http,
            cell,
            skew: Skew::new(),
            nonce: Mutex::new(None),
        })
    }

    pub fn cell(&self) -> &CellAddr {
        &self.cell
    }

    pub(crate) fn cell_now(&self) -> u64 {
        self.skew.now()
    }

    /// The cell's clock minus this device's in seconds, once this client
    /// has heard the cell's time; `None` before. One read gives both.
    pub(crate) fn cell_offset(&self) -> Option<i64> {
        self.skew.offset()
    }

    fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        self.http
            .request(method, format!("{}{path}", self.cell.base))
            .header(HOST, &self.cell.host)
    }

    /// An unsigned GET, such as `/v1/cell`.
    pub async fn get(&self, path: &str) -> Result<Reply, NetError> {
        let request = self.request(Method::GET, path).timeout(REQUEST);
        self.finish(request.send().await).await
    }

    /// A request whose only proof is a bearer: a contact or delivery token.
    pub async fn bearer(
        &self,
        method: Method,
        path: &str,
        token: &str,
        body: Option<Body<'_>>,
        headers: &[(&'static str, String)],
    ) -> Result<Reply, NetError> {
        let mut request = self
            .request(method, path)
            .timeout(REQUEST)
            .bearer_auth(token);
        for (name, value) in headers {
            request = request.header(*name, value);
        }
        if let Some(body) = body {
            request = request
                .header(CONTENT_TYPE, body.media_type)
                .body(body.bytes);
        }
        self.finish(request.send().await).await
    }

    /// A request signed by the device (K1). Retry a 401 once if the nonce
    /// was cached or the reply corrected the signing clock.
    pub async fn signed(
        &self,
        signer: &Signer<'_>,
        method: Method,
        path: &str,
        body: Option<Body<'_>>,
        headers: &[(&'static str, String)],
    ) -> Result<Reply, NetError> {
        read(
            self.signed_response(signer, method, path, body, headers)
                .await?,
        )
        .await
    }

    /// A signed operation with a finite deadline. Inspect headers before
    /// collecting the body when a refusal itself advertises a capability.
    pub(crate) async fn signed_response(
        &self,
        signer: &Signer<'_>,
        method: Method,
        path: &str,
        body: Option<Body<'_>>,
        headers: &[(&'static str, String)],
    ) -> Result<Response, NetError> {
        let body = body.map(|body| (bytes::Bytes::from(body.bytes), body.media_type));
        let mut may_retry = true;
        loop {
            let (nonce, cached) = self.take_nonce().await?;
            let mut request = self
                .signed_request_with(signer, &method, path, body.clone(), &nonce)
                .timeout(REQUEST);
            for (name, value) in headers {
                request = request.header(*name, value);
            }
            let response = request.send().await.map_err(|_| NetError::Unreachable)?;
            let moved = self.observe(response.headers());
            self.keep_nonce(response.headers());
            if may_retry && (cached || moved) && response.status() == StatusCode::UNAUTHORIZED {
                may_retry = false;
            } else {
                return Ok(response);
            }
        }
    }

    fn signed_request(
        &self,
        signer: &Signer<'_>,
        method: &Method,
        path: &str,
        body: Option<&[u8]>,
        media_type: Option<&str>,
        nonce: &str,
    ) -> Result<reqwest::RequestBuilder, NetError> {
        Ok(self.signed_request_with(
            signer,
            method,
            path,
            body.map(|bytes| {
                (
                    bytes::Bytes::copy_from_slice(bytes),
                    media_type.unwrap_or("application/json"),
                )
            }),
            nonce,
        ))
    }

    fn signed_request_with(
        &self,
        signer: &Signer<'_>,
        method: &Method,
        path: &str,
        body: Option<(bytes::Bytes, &str)>,
        nonce: &str,
    ) -> reqwest::RequestBuilder {
        let target = signing::target_uri(&self.cell.host, path);
        let signed = signing::sign_request(
            signer.key,
            signer.keyid,
            method.as_str(),
            &target,
            body.as_ref().map(|(bytes, _)| bytes.as_ref()),
            (self.skew.now(), nonce),
        );
        let mut request = self
            .request(method.clone(), path)
            .header("signature-input", signed.signature_input)
            .header("signature", signed.signature);
        if let (Some(digest), Some((bytes, media_type))) = (signed.content_digest, body) {
            request = request
                .header("content-digest", digest)
                .header(CONTENT_TYPE, media_type)
                .body(bytes);
        }
        request
    }

    /// The cached nonce, or a fresh one from `POST /v1/auth/challenges`.
    /// The flag says whether it came from the cache.
    async fn take_nonce(&self) -> Result<(String, bool), NetError> {
        let cached = self.nonce.lock().ok().and_then(|mut nonce| nonce.take());
        if let Some(nonce) = cached {
            return Ok((nonce, true));
        }
        Ok((self.challenge().await?.nonce, false))
    }

    async fn challenge(&self) -> Result<Challenge, NetError> {
        let request = self
            .request(Method::POST, "/v1/auth/challenges")
            .timeout(REQUEST);
        let reply = self.finish(request.send().await).await?;
        if reply.status != 201 {
            return Err(NetError::Unexpected);
        }
        reply.json()
    }

    fn keep_nonce(&self, headers: &HeaderMap) {
        let next = headers
            .get(HeaderName::from_static(NONCE))
            .and_then(|value: &HeaderValue| value.to_str().ok())
            .map(str::to_owned);
        if let (Some(next), Ok(mut nonce)) = (next, self.nonce.lock()) {
            *nonce = Some(next);
        }
    }

    fn observe(&self, headers: &HeaderMap) -> bool {
        headers
            .get(DATE)
            .and_then(|value| value.to_str().ok())
            .and_then(clock::http_date)
            .is_some_and(|cell| self.skew.observe(cell, clock::unix_seconds()))
    }

    async fn finish(
        &self,
        sent: Result<reqwest::Response, reqwest::Error>,
    ) -> Result<Reply, NetError> {
        let response = sent.map_err(|_| NetError::Unreachable)?;
        self.observe(response.headers());
        read(response).await
    }
}

async fn read(response: reqwest::Response) -> Result<Reply, NetError> {
    if response.status() == StatusCode::REQUEST_TIMEOUT {
        return Err(NetError::Unreachable);
    }
    read_reply(response).await
}

async fn read_reply(mut response: reqwest::Response) -> Result<Reply, NetError> {
    let status = response.status();
    let headers = std::mem::take(response.headers_mut());
    let body = response.bytes().await;
    if status.is_success() {
        let body = body.map_err(|_| NetError::Unreachable)?;
        Ok(Reply {
            status: status.as_u16(),
            headers,
            body: body.to_vec(),
        })
    } else {
        // The cell's retry instruction survives even if its problem body did not.
        Err(refusal::refused(
            status.as_u16(),
            &headers,
            body.as_deref().unwrap_or_default(),
        ))
    }
}
