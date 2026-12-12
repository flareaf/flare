//! The preview's passive policy, its one bounded request and its snapshot,
//! with no internet: synthetic resolvers, in-memory streams and paused time
//! (docs/guidelines/release.md R9; docs/guidelines/envelopes.md E11).

#![allow(clippy::expect_used, clippy::panic)]

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::fetch::{BoxFuture, Io, Network, Page, Refused, exchange, fetch};
use super::html::read_head;
use super::jpeg::scrubbed_jpeg;
use super::policy::{Target, eligible};
use super::snapshot::{self, LinkPreview, clean, from_page};
use crate::text::links::Syntax;

const PUBLIC: IpAddr = IpAddr::V4(Ipv4Addr::new(93, 184, 215, 14));

mod hardening;
mod policy;
mod stream;

/// A request that always holds.
pub(super) fn always(step: &mut dyn FnMut()) -> bool {
    step();
    true
}

/// A deadline past every test.
pub(super) fn later() -> tokio::time::Instant {
    tokio::time::Instant::now() + std::time::Duration::from_secs(60)
}

fn target() -> Target {
    eligible("https://news.flare-fixture.net/today").expect("eligible")
}

/// Answers each lookup from `answers` in turn and serves `reply` to the
/// one connection, recording where it connected.
struct Scripted {
    answers: Mutex<Vec<Vec<IpAddr>>>,
    lookups: AtomicUsize,
    connected: Mutex<Vec<SocketAddr>>,
    reply: Option<Vec<u8>>,
}

impl Scripted {
    fn new(answers: Vec<Vec<IpAddr>>, reply: Option<&[u8]>) -> Scripted {
        Scripted {
            answers: Mutex::new(answers),
            lookups: AtomicUsize::new(0),
            connected: Mutex::new(Vec::new()),
            reply: reply.map(<[u8]>::to_vec),
        }
    }
}

impl Network for Scripted {
    fn resolve<'a>(&'a self, _host: &'a str) -> BoxFuture<'a, io::Result<Vec<IpAddr>>> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        let mut answers = self.answers.lock().expect("answers");
        let next = if answers.is_empty() {
            Vec::new()
        } else {
            answers.remove(0)
        };
        Box::pin(async move { Ok(next) })
    }

    fn connect<'a>(
        &'a self,
        address: SocketAddr,
        _host: &'a str,
    ) -> BoxFuture<'a, io::Result<Box<dyn Io>>> {
        self.connected.lock().expect("connections").push(address);
        let reply = self.reply.clone();
        Box::pin(async move {
            let Some(reply) = reply else {
                // A site that never answers.
                return std::future::pending().await;
            };
            Ok(Box::new(serve(reply)) as Box<dyn Io>)
        })
    }
}

/// A stream whose far end reads the request and writes `reply`.
fn serve(reply: Vec<u8>) -> tokio::io::DuplexStream {
    let (client, mut site) = tokio::io::duplex(512 * 1024);
    tokio::spawn(async move {
        let mut request = [0u8; 2048];
        let _ = site.read(&mut request).await;
        let _ = site.write_all(&reply).await;
    });
    client
}

fn answer(head: &str, body: &str) -> Vec<u8> {
    format!("HTTP/1.1 200 OK\r\n{head}\r\n\r\n{body}").into_bytes()
}

const HTML: &str = "<html><head><title>Tides</title></head><body>…</body></html>";

async fn over(reply: Vec<u8>) -> Result<Page, Refused> {
    exchange(serve(reply), "news.flare-fixture.net", "/today").await
}

#[tokio::test]
async fn the_lookup_is_checked_once_and_used_as_checked() {
    let reply = answer("Content-Type: text/html", HTML);
    let mixed = Scripted::new(
        vec![vec![PUBLIC, "10.0.0.7".parse().expect("ip")]],
        Some(&reply),
    );
    assert_eq!(
        fetch(&mixed, &target(), later(), &always).await,
        Err(Refused::Blocked)
    );
    assert!(mixed.connected.lock().expect("connections").is_empty());

    // A name that would rebind on a second lookup is never looked up again.
    let rebinding = Scripted::new(
        vec![vec![PUBLIC], vec!["127.0.0.1".parse().expect("ip")]],
        Some(&reply),
    );
    let page = fetch(&rebinding, &target(), later(), &always)
        .await
        .expect("a page");
    assert!(page.0.contains("<title>Tides</title>"));
    assert_eq!(rebinding.lookups.load(Ordering::SeqCst), 1);
    assert_eq!(
        *rebinding.connected.lock().expect("connections"),
        vec![SocketAddr::new(PUBLIC, 443)]
    );
}

#[tokio::test(start_paused = true)]
async fn a_silent_site_times_out() {
    let silent = Scripted::new(vec![vec![PUBLIC]], None);
    assert_eq!(
        fetch(&silent, &target(), later(), &always).await,
        Err(Refused::Timeout)
    );
}

#[tokio::test]
async fn only_a_plain_bounded_html_answer_is_read() {
    let ok = over(answer("Content-Type: text/html; charset=UTF-8", HTML)).await;
    assert!(ok.is_ok_and(|page| page.0 == HTML));
    let redirect =
        b"HTTP/1.1 302 Found\r\nLocation: https://elsewhere.example-shop.de/\r\n\r\n".to_vec();
    assert_eq!(over(redirect).await, Err(Refused::Redirect));
    let missing = b"HTTP/1.1 404 Not Found\r\nContent-Type: text/html\r\n\r\n".to_vec();
    assert_eq!(over(missing).await, Err(Refused::Status));
    for (head, refused) in [
        ("Content-Type: application/json", Refused::Media),
        (
            "Content-Type: text/html; charset=iso-8859-1",
            Refused::Media,
        ),
        ("Content-Type: image/jpeg", Refused::Media),
        (
            "Content-Type: text/html\r\nContent-Encoding: gzip",
            Refused::Encoding,
        ),
        (
            "Content-Type: text/html\r\nTransfer-Encoding: gzip, chunked",
            Refused::Encoding,
        ),
    ] {
        assert_eq!(over(answer(head, HTML)).await, Err(refused), "{head}");
    }
    let huge_headers = answer(
        &format!("Content-Type: text/html\r\nX-Pad: {}", "a".repeat(20_000)),
        HTML,
    );
    assert_eq!(over(huge_headers).await, Err(Refused::Oversized));
}

#[tokio::test]
async fn huge_chunked_and_truncated_bodies() {
    let chunked = answer(
        "Content-Type: text/html\r\nTransfer-Encoding: chunked",
        "6\r\n<html>\r\n13\r\n<head><title>T</tit\r\n7\r\nle></he\r\n3\r\nad>\r\n0\r\n\r\n",
    );
    let page = over(chunked).await.expect("a chunked page");
    assert_eq!(read_head(&page.0).title.as_deref(), Some("T"));

    // No end to the head within the budget, with or without a length.
    let endless = format!("<html><head><title>{}", "x".repeat(200 * 1024));
    let closing = answer("Content-Type: text/html", &endless);
    assert_eq!(over(closing).await, Err(Refused::Oversized));
    let sized = answer(
        &format!(
            "Content-Type: text/html\r\nContent-Length: {}",
            endless.len()
        ),
        &endless,
    );
    assert_eq!(over(sized).await, Err(Refused::Oversized));
    let chunk = format!("{:x}\r\n{}\r\n", 64 * 1024, "y".repeat(64 * 1024));
    let chunks = answer(
        "Content-Type: text/html\r\nTransfer-Encoding: chunked",
        &format!("6\r\n<head>\r\n{chunk}{chunk}{chunk}0\r\n\r\n"),
    );
    assert_eq!(over(chunks).await, Err(Refused::Oversized));

    // Fewer bytes than promised, or a chunk stream that stops.
    let short = answer(
        "Content-Type: text/html\r\nContent-Length: 500",
        "<html><head>",
    );
    assert_eq!(over(short).await, Err(Refused::Truncated));
    let cut = answer(
        "Content-Type: text/html\r\nTransfer-Encoding: chunked",
        "20\r\n<html><head>",
    );
    assert_eq!(over(cut).await, Err(Refused::Truncated));
}

#[test]
fn the_head_gives_only_its_words_and_an_inline_jpeg() {
    let head = read_head(
        "<!doctype html><html><head><!-- <title>no</title> -->\
         <script>var t = '<title>no</title>';</script>\
         <title>Plain &amp; simple</title>\
         <meta name=\"twitter:title\" content=\"Twitter's\">\
         <meta property='og:title' content='Open &#x47;raph'>\
         <meta property=\"og:site_name\" content=\"bank.example\">\
         <meta property=\"og:image\" content=\"https://cdn.example-shop.de/a.jpg\">\
         <meta property=\"og:image\" content=\"data:image/jpeg;base64,AAAA\">\
         <meta name=description content=Unquoted>\
         </head><body><title>body</title><meta name=\"description\" content=\"no\">",
    );
    assert_eq!(head.best_title(), Some("Open Graph"));
    assert_eq!(head.title.as_deref(), Some("Plain & simple"));
    assert_eq!(head.best_description(), Some("Unquoted"));
    assert_eq!(head.image.as_deref(), Some("AAAA"));
}

#[test]
fn words_are_cleaned_and_cut_on_a_cluster() {
    assert_eq!(
        clean("  Tides\u{202E}\u{200B} at\n\tnoon \u{7}", 160, 640).as_deref(),
        Some("Tides at noon")
    );
    let long = "é".repeat(400);
    let cut = clean(&long, 160, 640).expect("words");
    assert_eq!(cut.chars().count(), 160);
    let flags = "\u{1F1EB}\u{1F1F7}".repeat(100);
    let cut = clean(&flags, 320, 1280).expect("flags");
    assert!(cut.len() <= 1280 && cut.len().is_multiple_of(8));
    assert_eq!(clean(" \u{200B} ", 160, 640), None);
}

/// A minimal 8-bit JPEG of `side`×`side` with an APP0 segment and `tail`
/// after its end.
pub(super) fn jpeg(side: u16, tail: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0xff, 0xd8];
    bytes.extend([0xff, 0xe0, 0x00, 0x07, b'J', b'F', b'I', b'F', 0]);
    bytes.extend([0xff, 0xdb, 0x00, 0x43, 0x00]);
    bytes.extend([1u8; 64]);
    let [hi, lo] = side.to_be_bytes();
    bytes.extend([0xff, 0xc0, 0x00, 0x0b, 8, hi, lo, hi, lo, 1, 1, 0x11, 0]);
    // A DC and an AC table, each one code for one symbol.
    for class in [0x00, 0x10] {
        bytes.extend([0xff, 0xc4, 0x00, 0x14, class, 1]);
        bytes.extend([0u8; 15]);
        bytes.push(0);
    }
    bytes.extend([0xff, 0xda, 0x00, 0x08, 1, 1, 0, 0, 0x3f, 0]);
    bytes.extend([0x12, 0x34, 0xff, 0x00, 0x56]);
    bytes.extend([0xff, 0xd9]);
    bytes.extend(tail);
    bytes
}

fn page_with_image(image: &[u8], kind: &str) -> String {
    format!(
        "<head><title>Tides</title><meta property=\"og:image\" content=\"data:{kind};base64,{}\"></head>",
        STANDARD.encode(image)
    )
}

#[test]
fn only_a_small_clean_inline_jpeg_is_kept_and_only_with_media() {
    let small = jpeg(64, &[]);
    let scrubbed = scrubbed_jpeg(&small, 128).expect("a valid thumbnail");
    assert!(!scrubbed.windows(4).any(|w| w == b"JFIF"));
    let url = "https://news.flare-fixture.net/today";
    let shown =
        from_page(&page_with_image(&small, "image/jpeg"), url, 0, true).expect("a snapshot");
    assert_eq!(shown.image, Some(STANDARD.encode(&scrubbed)));
    let off = from_page(&page_with_image(&small, "image/jpeg"), url, 0, false).expect("words");
    assert_eq!(off.image, None);
    for (image, kind) in [
        (jpeg(200, &[]), "image/jpeg"),
        (jpeg(64, b"trailing"), "image/jpeg"),
        (small.clone(), "image/png"),
        (vec![0x89, b'P', b'N', b'G'], "image/jpeg"),
    ] {
        let kept = from_page(&page_with_image(&image, kind), url, 0, true).expect("words");
        assert_eq!(kept.image, None, "{kind}");
    }
    assert_eq!(
        from_page("<head><script>x</script></head>", url, 0, true),
        None
    );
}

#[test]
fn a_received_snapshot_holds_only_against_its_own_text() {
    let url = "https://news.flare-fixture.net/today";
    let text = format!("See https://other.flare-fixture.net/x and {url}");
    let sent = LinkPreview {
        v: 1,
        url: url.to_owned(),
        occurrence: 1,
        title: Some("Tides".to_owned()),
        description: None,
        image: Some(STANDARD.encode(scrubbed_jpeg(&jpeg(16, &[]), 128).expect("jpeg"))),
    };
    let checked = sent
        .clone()
        .checked(&text, Syntax::Literal, true)
        .expect("it holds");
    assert_eq!(checked.host, "news.flare-fixture.net");
    assert!(checked.preview.image.is_some());
    let no_media = sent
        .clone()
        .checked(&text, Syntax::Literal, false)
        .expect("words");
    assert_eq!(no_media.preview.image, None);
    for wrong in [
        LinkPreview {
            occurrence: 0,
            ..sent.clone()
        },
        LinkPreview {
            url: format!("{url}/x"),
            ..sent.clone()
        },
        LinkPreview {
            title: Some(" Tides".to_owned()),
            ..sent.clone()
        },
        LinkPreview {
            title: Some("x".repeat(161)),
            ..sent.clone()
        },
        LinkPreview {
            title: None,
            description: None,
            ..sent.clone()
        },
        LinkPreview {
            v: 2,
            ..sent.clone()
        },
    ] {
        assert_eq!(wrong.checked(&text, Syntax::Literal, true), None);
    }
    let bad_image = LinkPreview {
        image: Some("not base64".to_owned()),
        ..sent.clone()
    };
    assert_eq!(
        bad_image
            .checked(&text, Syntax::Literal, true)
            .map(|c| c.preview.image),
        Some(None)
    );

    let wire = serde_json::to_string(&sent).expect("json");
    assert_eq!(LinkPreview::read(&wire), Some(sent));
    assert_eq!(LinkPreview::read(&wire.replace("\"v\":1", "\"v\":2")), None);
    assert_eq!(LinkPreview::read(&wire.replace("{", "{\"extra\":1,")), None);
    assert_eq!(LinkPreview::read("[]"), None);
    assert_eq!(snapshot::syntax_of(Some(1)), Syntax::V1);
    assert_eq!(snapshot::syntax_of(Some(9)), Syntax::Literal);
}
