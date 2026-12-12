//! Blobs in an S3 bucket (docs/guidelines/delivery.md D11, D13;
//! docs/deployment-roadmap.md): each request signed for 60 seconds with
//! the credentials of the environment, path-style, the object's key the
//! id's local part, sent on a client of the backend's own that speaks
//! HTTP/1.1 only, so a slow download holds one connection and not every
//! blob request's window. The provider sees encrypted bytes and an id. No
//! signed URL rides inside an error, and no answer's body is logged.

use std::io;
use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use axum::http::header;
use rusty_s3::{Bucket, Credentials, S3Action, UrlStyle};
use tokio_stream::StreamExt;
use tokio_util::io::ReaderStream;

use super::STREAM_TOTAL;
use super::backend::{BlobBackend, BlobError, ByteStream};
use crate::address::BlobId;
use crate::config::{Config, ConfigError};
use crate::state::StartError;

/// How long a signed request stays good.
const SIGNED_FOR: Duration = Duration::from_secs(60);
/// How long a whole object may take to go up: its pace is the cell's.
const PUT_WITHIN: Duration = Duration::from_secs(600);
/// How much of a refusal's body is read to find its code.
const REFUSAL_BYTES: usize = 4096;
/// The one code read from a refusal.
const NO_SUCH_KEY: &str = "<Code>NoSuchKey</Code>";
/// How much of the file one read of a PUT's body takes.
const PUT_CHUNK: usize = 64 * 1024;

pub struct S3Backend {
    bucket: Bucket,
    credentials: Credentials,
    http: reqwest::Client,
}

impl S3Backend {
    /// The backend of `bucket` at `config`'s endpoint. The settings were
    /// checked when read; an endpoint a bucket cannot be reached at is
    /// refused here.
    pub fn new(config: &Config, bucket: &str) -> Result<S3Backend, StartError> {
        let refuse = ConfigError::Invalid {
            name: "FLARE_S3_ENDPOINT",
            reason: "must be a URL",
        };
        let endpoint = config
            .s3_endpoint
            .as_deref()
            .and_then(|url| url.parse().ok());
        let endpoint = endpoint.ok_or(refuse.clone())?;
        let region = config.s3_region.clone();
        let bucket = Bucket::new(endpoint, UrlStyle::Path, bucket.to_owned(), region);
        let bucket = bucket.map_err(|_| refuse)?;
        let key = config.s3_access_key.clone().unwrap_or_default();
        let secret = config.s3_secret_key.clone().unwrap_or_default();
        // The one outbound client's settings, on HTTP/1.1 alone.
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("flare-server")
            .http1_only()
            .build()
            .map_err(io::Error::other)?;
        Ok(S3Backend {
            bucket,
            credentials: Credentials::new(key, secret),
            http,
        })
    }
}

/// A transport error, its URL dropped: a signed URL is good until it
/// expires.
fn transport(error: reqwest::Error) -> io::Error {
    io::Error::other(error.without_url())
}

/// Whether a refusal is S3's "no such key": its body's first 4 KiB name the
/// code. Nothing else of it is read or kept.
async fn no_such_key(mut response: reqwest::Response) -> bool {
    let mut body = Vec::new();
    while body.len() < REFUSAL_BYTES {
        match response.chunk().await {
            Ok(Some(chunk)) => body.extend_from_slice(&chunk),
            _ => break,
        }
    }
    body.truncate(REFUSAL_BYTES);
    body.windows(NO_SUCH_KEY.len())
        .any(|window| window == NO_SUCH_KEY.as_bytes())
}

/// What an answer that is not 2xx means: "no such key" when it is a 404
/// that says so, the provider's status otherwise.
async fn refused(response: reqwest::Response) -> BlobError {
    let status = response.status().as_u16();
    if status == 404 && no_such_key(response).await {
        BlobError::NotFound
    } else {
        BlobError::Provider(status)
    }
}

#[async_trait]
impl BlobBackend for S3Backend {
    async fn put_file(&self, id: &BlobId, file: &Path) -> Result<(), BlobError> {
        let opened = tokio::fs::File::open(file).await.map_err(BlobError::Io)?;
        let size = opened.metadata().await.map_err(BlobError::Io)?.len();
        let key = id.address().local();
        let url = self
            .bucket
            .put_object(Some(&self.credentials), key)
            .sign(SIGNED_FOR);
        let body = reqwest::Body::wrap_stream(ReaderStream::with_capacity(opened, PUT_CHUNK));
        let sent = self
            .http
            .put(url)
            .header(header::CONTENT_LENGTH, size)
            .body(body)
            .timeout(PUT_WITHIN)
            .send()
            .await;
        let response = sent.map_err(|error| BlobError::Io(transport(error)))?;
        let status = response.status();
        if status.is_success() {
            Ok(())
        } else {
            // A PUT never has a missing key: a 404 is the bucket's.
            Err(BlobError::Provider(status.as_u16()))
        }
    }

    async fn get_range(&self, id: &BlobId, start: u64, len: u64) -> Result<ByteStream, BlobError> {
        let key = id.address().local();
        let url = self
            .bucket
            .get_object(Some(&self.credentials), key)
            .sign(SIGNED_FOR);
        let last = start.saturating_add(len).saturating_sub(1);
        let sent = self
            .http
            .get(url)
            .header(header::RANGE, format!("bytes={start}-{last}"))
            .timeout(STREAM_TOTAL)
            .send()
            .await;
        let response = sent.map_err(|error| BlobError::Io(transport(error)))?;
        let status = response.status();
        if !status.is_success() {
            return Err(refused(response).await);
        }
        // A range was asked for: a whole object would be served as bytes
        // of another offset.
        if status.as_u16() != 206 {
            return Err(BlobError::Provider(status.as_u16()));
        }
        let bytes = response
            .bytes_stream()
            .map(|chunk| chunk.map_err(transport));
        Ok(Box::pin(bytes))
    }

    async fn delete(&self, id: &BlobId) -> Result<(), BlobError> {
        let key = id.address().local();
        let url = self
            .bucket
            .delete_object(Some(&self.credentials), key)
            .sign(SIGNED_FOR);
        let sent = self.http.delete(url).send().await;
        let response = sent.map_err(|error| BlobError::Io(transport(error)))?;
        if response.status().is_success() {
            return Ok(());
        }
        match refused(response).await {
            BlobError::NotFound => Ok(()),
            other => Err(other),
        }
    }
}
