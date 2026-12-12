//! The one client that calls another cell (docs/guidelines/cells.md C1, C5; keys.md K1).
//!
//! It has a connection pool of its own, HTTP/1.1 only, so a slow relayed
//! body holds one connection and never another request's window. It signs
//! every request with this cell's key, for the peer's host, over a nonce
//! that peer gave and over what the request states. Nonces come in batches
//! from the peer's `POST /v1/cells/nonces`, bound to this cell, and with
//! every answer; each is kept until `NONCE_KEPT_SECS` after the request
//! that brought it was sent, which the peer made it after.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::body::Bytes;
use axum::http::{HeaderMap, Method, StatusCode, header};
use reqwest::Url;
use serde::Deserialize;
use tokio_stream::StreamExt;

use super::{ANSWER_CAP, PEER_WITHIN, PeerEntry, Peers, UNREACHABLE};
use crate::auth::nonce::FLARE_NONCE;
use crate::auth::signature::{CONTENT_DIGEST, SIGNATURE_INPUT, STATEMENT_DIGEST, Signer, sign};
use crate::auth::tokens::random;
use crate::blobs::STREAM_TOTAL;
use crate::cell_key::CellKey;
use crate::cells::forward::Outgoing;
use crate::cells::header_value;
use crate::error::{ApiError, ApiResult};
use crate::refusal;
use crate::state::Clock;

/// How many nonces are kept for one peer: a bound on memory, far above
/// what a busy pair of cells holds.
const KEPT_NONCES: usize = 1024;
/// How long a kept nonce is used after the request that brought it was
/// sent: less than the 300 seconds a nonce lives.
const NONCE_KEPT_SECS: i64 = 240;
/// Where a peer gives a batch of nonces.
const NONCES_PATH: &str = "/v1/cells/nonces";

/// The one client that calls another cell.
pub struct PeerClient {
    http: reqwest::Client,
    key: Arc<CellKey>,
    peers: Arc<Peers>,
    clock: Clock,
    own_host: String,
    /// Per peer host, the nonces it gave, oldest first, each with the time
    /// the request that brought it was sent. Each is used once.
    nonces: Mutex<HashMap<String, VecDeque<(String, i64)>>>,
    /// Per peer host: one batch is asked for at a time, and the requests
    /// that found no nonce wait for it.
    asking: HashMap<String, tokio::sync::Mutex<()>>,
    /// Drawn at start and held only here: what a client's network key is
    /// keyed with again for each peer (decision 33).
    pub(in crate::cells) network_secret: [u8; 32],
}

impl PeerClient {
    /// `http` is this client's own: HTTP/1.1 only, no proxy, no redirect.
    pub fn new(
        http: reqwest::Client,
        key: Arc<CellKey>,
        peers: Arc<Peers>,
        clock: Clock,
        own_host: String,
    ) -> PeerClient {
        let asking = peers
            .hosts()
            .map(|host| (host.to_owned(), Default::default()));
        PeerClient {
            http,
            key,
            asking: asking.collect(),
            peers,
            clock,
            own_host,
            nonces: Mutex::default(),
            network_secret: random::<32>(),
        }
    }

    /// Sends one request to the peer `host`. A body travels with its
    /// digest. A 403 `not a cell of this server` is sent once more over a
    /// nonce just given; a second one is logged `peer_refused` and is this
    /// cell's 503, as is a peer that cannot be reached or does not answer
    /// within `PEER_WITHIN`. Any other answer is returned as it came.
    pub async fn send(
        &self,
        host: &str,
        method: Method,
        path_and_query: &str,
        headers: HeaderMap,
        body: Bytes,
    ) -> ApiResult<reqwest::Response> {
        let call = self.call(host, method, path_and_query, headers, body, PEER_WITHIN)?;
        tokio::time::timeout(PEER_WITHIN, self.send_within(&call, None))
            .await
            .map_err(|_| UNREACHABLE)?
    }

    /// `send` for a body that may be read for long: the request's total
    /// time is `STREAM_TOTAL`, the reading of the answer included, and the
    /// answer's head is waited for at most `head_within`, when given. A
    /// streamed body is sent once: a refusal of it is the 503 at once.
    pub async fn send_stream(
        &self,
        host: &str,
        method: Method,
        path_and_query: &str,
        headers: HeaderMap,
        body: Outgoing,
        head_within: Option<Duration>,
    ) -> ApiResult<reqwest::Response> {
        let (whole, stream) = match body {
            Outgoing::Whole(bytes) => (bytes, None),
            Outgoing::Stream(stream) => (Bytes::new(), Some(stream)),
        };
        let call = self.call(host, method, path_and_query, headers, whole, STREAM_TOTAL)?;
        let within = head_within.unwrap_or(STREAM_TOTAL);
        tokio::time::timeout(within, self.send_within(&call, stream))
            .await
            .map_err(|_| UNREACHABLE)?
    }

    fn call(
        &self,
        host: &str,
        method: Method,
        path_and_query: &str,
        headers: HeaderMap,
        body: Bytes,
        total: Duration,
    ) -> ApiResult<Call<'_>> {
        let peer = self
            .peers
            .get(host)
            .ok_or(ApiError::Internal("not a peer"))?;
        let url = peer
            .url
            .join(path_and_query)
            .map_err(|_| ApiError::Internal("peer path"))?;
        // Signed as the peer will read it: its own host, and the path and
        // query as the parsed URL sends them.
        let query = url.query().map(|query| format!("?{query}"));
        let (path, query) = (url.path(), query.unwrap_or_default());
        let target = format!("https://{}{path}{query}", peer.host);
        Ok(Call {
            peer,
            url,
            target,
            method,
            headers,
            body,
            total,
        })
    }

    async fn send_within(
        &self,
        call: &Call<'_>,
        stream: Option<reqwest::Body>,
    ) -> ApiResult<reqwest::Response> {
        let once = stream.is_some();
        let nonce = self.nonce(call.peer).await?;
        let (response, refused) = self.attempt(call, &nonce, stream).await?;
        if !refused {
            return Ok(response);
        }
        if !once {
            // A nonce that expired or was spent is refused like a key the
            // peer does not list: once more, over a nonce just given.
            let nonce = self.batch(call.peer).await?;
            let (response, refused) = self.attempt(call, &nonce, None).await?;
            if !refused {
                return Ok(response);
            }
        }
        // The peer does not take this cell's signature: this server's own
        // fault, never the client's.
        let cell = call.peer.host.as_str();
        tracing::warn!(code = "peer_refused", cell, "peer");
        Err(ApiError::Unavailable(refusal::PEER_REFUSED))
    }

    /// Sends the request once, signed over `nonce`, and keeps the next
    /// nonce its answer brings. Says whether the answer is the peer's
    /// refusal of this cell's signature. A `stream` is sent as the body,
    /// which the signature then does not cover.
    async fn attempt(
        &self,
        call: &Call<'_>,
        nonce: &str,
        stream: Option<reqwest::Body>,
    ) -> ApiResult<(reqwest::Response, bool)> {
        let body = (!call.body.is_empty()).then_some(&call.body[..]);
        let sent = self.clock.unix();
        let by = Signer {
            key: &self.key,
            keyid: &self.own_host,
            nonce: Some(nonce),
            created: sent,
        };
        let signed = sign(&by, &call.method, &call.target, body, Some(&call.headers));
        let mut headers = call.headers.clone();
        headers.insert(header::HOST, header_value(&call.peer.host)?);
        headers.insert(SIGNATURE_INPUT, header_value(&signed.signature_input)?);
        headers.insert("signature", header_value(&signed.signature)?);
        if let Some(statement) = &signed.statement_digest {
            headers.insert(STATEMENT_DIGEST, header_value(statement)?);
        }
        let mut request = self
            .http
            .request(call.method.clone(), call.url.clone())
            .timeout(call.total);
        if let Some(digest) = &signed.content_digest {
            headers.insert(CONTENT_DIGEST, header_value(digest)?);
            request = request.body(call.body.clone());
        } else if let Some(stream) = stream {
            request = request.body(stream);
        }
        let response = request
            .headers(headers)
            .send()
            .await
            .map_err(|_| UNREACHABLE)?;
        if let Some(next) = response.headers().get(FLARE_NONCE)
            && let Ok(next) = next.to_str()
        {
            self.keep_nonce(&call.peer.host, next.to_owned(), sent);
        }
        if response.status() != StatusCode::FORBIDDEN {
            return Ok((response, false));
        }
        // A 403 is read to learn whose it is, and handed back whole.
        let (status, headers) = (response.status(), response.headers().clone());
        let bytes = read_capped(response, ANSWER_CAP).await?;
        let detail = serde_json::from_slice::<serde_json::Value>(&bytes).ok();
        let refused = detail.is_some_and(|problem| problem["detail"] == refusal::NOT_A_CELL.detail);
        let mut back = axum::http::Response::new(bytes);
        *back.status_mut() = status;
        *back.headers_mut() = headers;
        Ok((reqwest::Response::from(back), refused))
    }

    /// A nonce for `peer`: a kept one, or the first of a new batch. While
    /// one request asks for a batch, the others wait and take from it.
    async fn nonce(&self, peer: &PeerEntry) -> ApiResult<String> {
        if let Some(nonce) = self.kept_nonce(&peer.host) {
            return Ok(nonce);
        }
        let Some(asking) = self.asking.get(&peer.host) else {
            return self.batch(peer).await;
        };
        let _asking = asking.lock().await;
        match self.kept_nonce(&peer.host) {
            Some(nonce) => Ok(nonce),
            None => self.batch(peer).await,
        }
    }

    /// Asks `peer` for a batch of nonces bound to this cell, keeps all but
    /// the first and returns that one.
    async fn batch(&self, peer: &PeerEntry) -> ApiResult<String> {
        #[derive(Deserialize)]
        struct Batch {
            nonces: Vec<String>,
        }
        let url = peer
            .url
            .join(NONCES_PATH)
            .map_err(|_| ApiError::Internal("peer path"))?;
        let target = format!("https://{}{NONCES_PATH}", peer.host);
        let sent = self.clock.unix();
        let by = Signer {
            key: &self.key,
            keyid: &self.own_host,
            nonce: None,
            created: sent,
        };
        let stated = HeaderMap::new();
        let signed = sign(&by, &Method::POST, &target, None, Some(&stated));
        let mut request = self
            .http
            .post(url)
            .header(header::HOST, header_value(&peer.host)?)
            .header(SIGNATURE_INPUT, header_value(&signed.signature_input)?)
            .header("signature", header_value(&signed.signature)?);
        if let Some(statement) = &signed.statement_digest {
            request = request.header(STATEMENT_DIGEST, header_value(statement)?);
        }
        let response = request
            .timeout(PEER_WITHIN)
            .send()
            .await
            .map_err(|_| UNREACHABLE)?;
        if response.status() != StatusCode::CREATED {
            return Err(UNREACHABLE);
        }
        let bytes = read_capped(response, ANSWER_CAP).await?;
        let batch: Batch = serde_json::from_slice(&bytes).map_err(|_| UNREACHABLE)?;
        let mut nonces = batch.nonces.into_iter();
        let first = nonces.next().ok_or(UNREACHABLE)?;
        for nonce in nonces {
            self.keep_nonce(&peer.host, nonce, sent);
        }
        Ok(first)
    }

    /// The oldest nonce kept for `host` that is still young enough, taken
    /// out so no other request signs with it.
    fn kept_nonce(&self, host: &str) -> Option<String> {
        let oldest = self.clock.unix() - NONCE_KEPT_SECS;
        let mut nonces = self.nonces.lock().unwrap_or_else(PoisonError::into_inner);
        let kept = nonces.get_mut(host)?;
        while let Some((nonce, sent)) = kept.pop_front() {
            if sent > oldest {
                return Some(nonce);
            }
        }
        None
    }

    /// Keeps `nonce` for `host`, timed from `sent`, when the request that
    /// brought it was sent.
    fn keep_nonce(&self, host: &str, nonce: String, sent: i64) {
        let mut nonces = self.nonces.lock().unwrap_or_else(PoisonError::into_inner);
        let kept = nonces.entry(host.to_owned()).or_default();
        if kept.len() == KEPT_NONCES {
            kept.pop_front();
        }
        kept.push_back((nonce, sent));
    }
}

/// A peer's answer read whole, at most `cap` bytes of it: a longer one is
/// a peer that cannot be listened to, as one that does not answer.
pub async fn read_capped(response: reqwest::Response, cap: usize) -> ApiResult<Bytes> {
    let cap_bytes = u64::try_from(cap).unwrap_or(u64::MAX);
    if response.content_length().is_some_and(|len| len > cap_bytes) {
        return Err(UNREACHABLE);
    }
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| UNREACHABLE)?;
        if body.len().saturating_add(chunk.len()) > cap {
            return Err(UNREACHABLE);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(body))
}

/// One request, as `send` was asked for it.
struct Call<'p> {
    peer: &'p PeerEntry,
    url: Url,
    target: String,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
    /// The request's whole time, the reading of the answer included.
    total: Duration,
}
