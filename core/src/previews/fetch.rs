//! The one request a sender's consent allows: a stateless HTTPS GET of one
//! eligible page, to an address resolved once and checked public, bounded
//! in time and in every byte it reads (docs/guidelines/release.md R9;
//! docs/guidelines/envelopes.md E11; docs/guidelines/observability.md).
//!
//! No proxy, no redirect, no cookie, no credential, no referrer, no cache
//! and no client identifier; identity encoding only, HTML only, at most
//! 16 KiB of headers and 128 KiB of body on the wire, five seconds in all.
//! A redirect, an error status, a compressed or non-HTML answer, a
//! truncated or oversized one all end in no preview. Nothing about the
//! request or its answer is logged.

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::task::Poll;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::policy::{self, Target};

/// The whole request, from the name lookup to the last byte read.
pub const TOTAL: Duration = Duration::from_secs(5);
pub(crate) const MAX_HEADER_BYTES: usize = 16 * 1024;
pub(crate) const MAX_BODY_BYTES: usize = 128 * 1024;
/// The longest chunk-size line read.
const MAX_CHUNK_LINE: usize = 64;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A byte stream to one site, already through TLS for the real network.
pub trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

/// How a preview reaches the network: one name lookup, then one connection
/// to an address that lookup returned. The app gives [`PublicNetwork`];
/// tests give a recording one.
pub trait Network: Send + Sync {
    fn resolve<'a>(&'a self, host: &'a str) -> BoxFuture<'a, io::Result<Vec<IpAddr>>>;
    /// A stream to `address`, verified as `host` when it is TLS.
    fn connect<'a>(
        &'a self,
        address: SocketAddr,
        host: &'a str,
    ) -> BoxFuture<'a, io::Result<Box<dyn Io>>>;
}

/// Why a fetch gave no page; each ends in no preview, said the same way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    /// Cancelled, suspended, torn down or no longer offered.
    Stopped,
    Unresolved,
    Blocked,
    Connect,
    Timeout,
    Status,
    Redirect,
    Encoding,
    Media,
    Oversized,
    Truncated,
    Malformed,
}

/// The page as text: at most [`MAX_BODY_BYTES`], cut after its head when
/// that came first.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Page(pub String);

/// Each transport poll runs in one critical section with revocation. No
/// lock survives a pending poll; a cancelled request cannot reconnect,
/// resume a TLS handshake, write or flush its GET on a later poll.
pub(crate) type Live<'a> = &'a (dyn Fn(&mut dyn FnMut()) -> bool + Send + Sync);

/// The one GET of `target`, until the earlier of the consent deadline and
/// the transport cap. Authority and expiry are checked before every poll.
pub(crate) async fn fetch(
    network: &dyn Network,
    target: &Target,
    deadline: tokio::time::Instant,
    live: Live<'_>,
) -> Result<Page, Refused> {
    let until = deadline.min(tokio::time::Instant::now() + TOTAL);
    tokio::time::timeout_at(
        until,
        under(until, live, async {
            let answers = network
                .resolve(&target.host)
                .await
                .map_err(|_| Refused::Unresolved)?;
            // The whole answer set must be public, and the address checked is
            // the address used: no second lookup can rebind it.
            if !policy::all_public(&answers) {
                return Err(Refused::Blocked);
            }
            let address = SocketAddr::new(answers[0], 443);
            let stream = network
                .connect(address, &target.host)
                .await
                .map_err(|_| Refused::Connect)?;
            exchange(stream, &target.host, &target.path).await
        }),
    )
    .await
    .unwrap_or(Err(Refused::Timeout))
}

/// Polls the complete transport under the registry gate; it also checks
/// the absolute deadline before polling (timeout alone polls the inner
/// future first). Body parsing yields periodically.
async fn under<F>(until: tokio::time::Instant, live: Live<'_>, step: F) -> Result<Page, Refused>
where
    F: Future<Output = Result<Page, Refused>>,
{
    let mut step = std::pin::pin!(step);
    std::future::poll_fn(|cx| {
        let mut polled = Poll::Ready(Err(Refused::Stopped));
        live(&mut || {
            polled = if tokio::time::Instant::now() >= until {
                Poll::Ready(Err(Refused::Timeout))
            } else {
                step.as_mut().poll(cx)
            };
        });
        polled
    })
    .await
}

/// One HTTP/1.1 request and its bounded answer over `stream`.
pub(crate) async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    host: &str,
    path: &str,
) -> Result<Page, Refused> {
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nAccept: text/html\r\n\
         Accept-Encoding: identity\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .await
        .map_err(|_| Refused::Connect)?;
    stream.flush().await.map_err(|_| Refused::Connect)?;
    let mut reader = Bounded::new(stream);
    let head = reader.head().await?;
    let answer = Answer::parse(&head)?;
    let mut body = Vec::new();
    match answer.length {
        Length::Chunked => reader.chunked(&mut body).await?,
        Length::Exact(len) => reader.exact(&mut body, len).await?,
        Length::Close => reader.until_close(&mut body).await?,
    }
    Ok(Page(String::from_utf8_lossy(&body).into_owned()))
}

enum Length {
    Chunked,
    Exact(usize),
    Close,
}

struct Answer {
    length: Length,
}

impl Answer {
    fn parse(head: &[u8]) -> Result<Answer, Refused> {
        let text = std::str::from_utf8(head).map_err(|_| Refused::Malformed)?;
        let mut lines = text.split("\r\n");
        let status = lines.next().ok_or(Refused::Malformed)?;
        let mut parts = status.splitn(3, ' ');
        let version = parts.next().unwrap_or_default();
        if version != "HTTP/1.1" && version != "HTTP/1.0" {
            return Err(Refused::Malformed);
        }
        match parts.next().unwrap_or_default() {
            "200" => {}
            code if code.starts_with('3') => return Err(Refused::Redirect),
            _ => return Err(Refused::Status),
        }
        let (mut media, mut length, mut chunked) = (None, None, false);
        for line in lines.filter(|line| !line.is_empty()) {
            let (name, value) = line.split_once(':').ok_or(Refused::Malformed)?;
            let value = value.trim();
            match name.trim().to_ascii_lowercase().as_str() {
                "content-type" if media.is_none() => media = Some(value.to_ascii_lowercase()),
                "content-type" => return Err(Refused::Media),
                "content-encoding" if !value.eq_ignore_ascii_case("identity") => {
                    return Err(Refused::Encoding);
                }
                "transfer-encoding" if value.eq_ignore_ascii_case("chunked") && !chunked => {
                    chunked = true;
                }
                "transfer-encoding" => return Err(Refused::Encoding),
                "content-length" if length.is_none() => {
                    length = Some(value.parse::<usize>().map_err(|_| Refused::Malformed)?);
                }
                "content-length" => return Err(Refused::Malformed),
                _ => {}
            }
        }
        if !media.as_deref().is_some_and(html) {
            return Err(Refused::Media);
        }
        Ok(Answer {
            length: match (chunked, length) {
                (true, Some(_)) => return Err(Refused::Malformed),
                (true, None) => Length::Chunked,
                (false, Some(len)) => Length::Exact(len),
                (false, None) => Length::Close,
            },
        })
    }
}

/// HTML in UTF-8 (or with no charset named, read as UTF-8).
fn html(media: &str) -> bool {
    let mut parts = media.split(';').map(str::trim);
    let essence = parts.next().unwrap_or_default();
    (essence == "text/html" || essence == "application/xhtml+xml")
        && parts.all(|param| match param.split_once('=') {
            Some(("charset", charset)) => {
                matches!(charset.trim_matches('"'), "utf-8" | "utf8" | "us-ascii")
            }
            _ => true,
        })
}

/// Reads with every byte counted: the head against its own bound, the
/// body's wire bytes (chunk framing included) against the body's. The head
/// tokenizer is carried across reads, and every few reads the task yields,
/// so a response in thousands of tiny pieces still lets the timeout and
/// Cancel run.
struct Bounded<S> {
    stream: S,
    buffer: Vec<u8>,
    wire: usize,
    reader: super::html::HeadReader,
    reads: u32,
}

/// Reads between two yields to the runtime.
const READS_PER_YIELD: u32 = 32;

impl<S: AsyncRead + Unpin> Bounded<S> {
    fn new(stream: S) -> Self {
        Bounded {
            stream,
            buffer: Vec::with_capacity(4096),
            wire: 0,
            reader: super::html::HeadReader::default(),
            reads: 0,
        }
    }

    /// More bytes into the buffer; `false` at the end of the stream.
    async fn fill(&mut self, limit: usize) -> Result<bool, Refused> {
        if self.buffer.len() >= limit {
            return Err(Refused::Oversized);
        }
        self.reads = self.reads.wrapping_add(1);
        if self.reads.is_multiple_of(READS_PER_YIELD) {
            tokio::task::yield_now().await;
        }
        let mut chunk = [0u8; 4096];
        let want = chunk.len().min(limit - self.buffer.len());
        let read = self
            .stream
            .read(&mut chunk[..want])
            .await
            .map_err(|_| Refused::Truncated)?;
        self.buffer.extend_from_slice(&chunk[..read]);
        Ok(read > 0)
    }

    /// The status line and headers, without the blank line that ends them.
    async fn head(&mut self) -> Result<Vec<u8>, Refused> {
        loop {
            if let Some(end) = find(&self.buffer, b"\r\n\r\n") {
                let head = self.buffer[..end].to_vec();
                self.buffer.drain(..end + 4);
                return Ok(head);
            }
            if !self.fill(MAX_HEADER_BYTES).await? {
                return Err(Refused::Truncated);
            }
        }
    }

    /// Moves up to `want` buffered or newly read body bytes into `body`,
    /// stopping once the head has ended; `false` at the end of the stream.
    async fn take(&mut self, body: &mut Vec<u8>, want: usize) -> Result<bool, Refused> {
        if self.buffer.is_empty() {
            let room = MAX_BODY_BYTES.saturating_sub(self.wire);
            if room == 0 {
                return Err(Refused::Oversized);
            }
            if !self.fill(room.min(4096)).await? {
                return Ok(false);
            }
            self.wire += self.buffer.len();
        }
        let n = want.min(self.buffer.len());
        body.extend(self.buffer.drain(..n));
        Ok(true)
    }

    async fn exact(&mut self, body: &mut Vec<u8>, len: usize) -> Result<(), Refused> {
        self.wire = self.buffer.len();
        while body.len() < len {
            if self.reader.feed(body) {
                return Ok(());
            }
            if !self.take(body, len - body.len()).await? {
                return Err(Refused::Truncated);
            }
        }
        Ok(())
    }

    async fn until_close(&mut self, body: &mut Vec<u8>) -> Result<(), Refused> {
        self.wire = self.buffer.len();
        while !self.reader.feed(body) && self.take(body, usize::MAX).await? {}
        Ok(())
    }

    async fn chunked(&mut self, body: &mut Vec<u8>) -> Result<(), Refused> {
        self.wire = self.buffer.len();
        loop {
            if self.reader.feed(body) {
                return Ok(());
            }
            let mut line = Vec::new();
            while find(&line, b"\r\n").is_none() {
                if line.len() > MAX_CHUNK_LINE {
                    return Err(Refused::Malformed);
                }
                if !self.take(&mut line, 1).await? {
                    return Err(Refused::Truncated);
                }
            }
            let line =
                std::str::from_utf8(&line[..line.len() - 2]).map_err(|_| Refused::Malformed)?;
            let size = line.split(';').next().unwrap_or_default().trim();
            let size = usize::from_str_radix(size, 16).map_err(|_| Refused::Malformed)?;
            if size == 0 {
                return Ok(());
            }
            let target = body.len().checked_add(size).ok_or(Refused::Oversized)?;
            while body.len() < target {
                if self.reader.feed(body) {
                    return Ok(());
                }
                if !self.take(body, target - body.len()).await? {
                    return Err(Refused::Truncated);
                }
            }
            let mut end = Vec::new();
            while end.len() < 2 {
                let want = 2 - end.len();
                if !self.take(&mut end, want).await? {
                    return Err(Refused::Truncated);
                }
            }
            if end != b"\r\n" {
                return Err(Refused::Malformed);
            }
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}
