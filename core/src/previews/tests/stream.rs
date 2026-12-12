//! The head is found incrementally: a complete head-ending tag stops the
//! read, a split one waits for its end, and a response in thousands of
//! one-byte chunks costs one pass (docs/guidelines/release.md R9).

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::super::fetch::exchange;
use super::super::html::{HeadReader, read_head};

#[test]
fn fed_a_byte_at_a_time_the_head_reads_the_same() {
    let page = "<html><head><!-- <body> --><script>'</head>'</script>\
                <meta name=\"description\" content=\"A &amp; B\">\
                <title>T &#233;</title></head><body>x</body>";
    let whole = read_head(page);
    assert!(whole.ended);
    let bytes = page.as_bytes();
    let mut reader = HeadReader::default();
    let mut ended_at = None;
    for end in 1..=bytes.len() {
        if reader.feed(&bytes[..end]) {
            ended_at = Some(end);
            break;
        }
    }
    // It stopped only once `</head>` was whole.
    let end = ended_at.expect("the head ends");
    assert!(page[..end].ends_with("</head>"));
    assert_eq!(reader.finish(&bytes[..end]), whole);
}

#[test]
fn a_split_head_ending_tag_waits_for_its_end() {
    for partial in [
        "<head><title>T</title></hea",
        "<head><title>T</title><bod",
        "<head></head",
    ] {
        let mut reader = HeadReader::default();
        assert!(!reader.feed(partial.as_bytes()), "{partial}");
    }
    // A longer name is not the head's end.
    assert!(!read_head("<head><bodyguard>").ended);
    assert!(!read_head("<head></header>").ended);
    assert!(read_head("<head><body class=x>").ended);
}

#[tokio::test]
async fn thousands_of_one_byte_chunks_cost_one_pass() {
    let html = format!(
        "<head><!--{}--><title>Tides</title></head><body>",
        "x".repeat(18_000)
    );
    let mut reply = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\
                      Transfer-Encoding: chunked\r\n\r\n"
        .to_vec();
    for byte in html.bytes() {
        reply.extend_from_slice(b"1\r\n");
        reply.push(byte);
        reply.extend_from_slice(b"\r\n");
    }
    reply.extend_from_slice(b"0\r\n\r\n");
    // A narrow pipe: the reader sees the chunks a few at a time.
    let (client, mut site) = tokio::io::duplex(64);
    tokio::spawn(async move {
        let mut request = [0u8; 2048];
        let _ = site.read(&mut request).await;
        let _ = site.write_all(&reply).await;
    });
    let page = tokio::time::timeout(
        Duration::from_secs(5),
        exchange(client, "news.flare-fixture.net", "/today"),
    )
    .await
    .expect("read well within the timeout")
    .expect("a page");
    assert_eq!(read_head(&page.0).title.as_deref(), Some("Tides"));
}

#[test]
fn hyphenated_names_never_end_the_head_or_raw_text_across_reads() {
    let page = "<head><body-x><script>ignored</script-x><body></head>\
                </script><title>Kept</title></head>";
    let mut reader = HeadReader::default();
    let end = page.len();
    for size in 1..end {
        assert!(
            !reader.feed(&page.as_bytes()[..size]),
            "premature end at {size}"
        );
    }
    assert!(reader.feed(page.as_bytes()));
    assert_eq!(
        reader.finish(page.as_bytes()).title.as_deref(),
        Some("Kept")
    );
}
