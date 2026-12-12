//! Blob streams against `contracts/blob_stream.json`
//! (docs/guidelines/delivery.md D11; `tmp/flare-backend/roadmap/index.md`
//! row 28): the format a device encrypts a file in, which the server never
//! reads, written here with a second encoder and decoder from fixed bytes.
//! With `FLARE_WRITE_VECTORS=1`, `blob_stream_vectors_are_current` writes
//! the file; without it the file must hold what this one makes.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::path::PathBuf;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use flare_server::blobs::{is_padme, padme};
use hkdf::Hkdf;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use support::TestCell;
use support::client::TestClient;
use support::group::TestGroup;

const FILE: &str = "blob_stream.json";

const BLOB_STREAM_FORMAT: &str = "Blob streams (docs/guidelines/delivery.md D11): a file is encrypted on the device with a file key of 32 random \
bytes, which travels inside the MLS message with the blob's id; the server never reads this format. A stream \
is a 16-byte random nonce, then sealed chunks. The payload key is HKDF-SHA256 with ikm the file key, salt the \
nonce and info the 13 ASCII bytes \"flare blob v1\", 32 bytes long. The plaintext P is the file's length as an \
8-byte big-endian unsigned integer, then the file, then zero bytes. P is cut into chunks of 65536 bytes, the \
last of 1 to 65536 bytes. Chunk i is sealed with ChaCha20-Poly1305 under the payload key, with an empty \
associated data and the 12-byte nonce i as an 11-byte big-endian integer followed by one flag byte, 0x01 on \
the last chunk and 0x00 on every other; each sealed chunk is its chunk and a 16-byte tag. The stream's length \
T is a Padmé length: with n the file's length and c = max(1, ceil((8 + n) / 65536)), T is padme(16 + 8 + n + \
16c), and while (T − 16) mod 65552 is between 1 and 16, T is padme(T + 1) (a last chunk of no bytes; no length \
up to 256 MiB meets it). Then c = ceil((T − 16) / 65552) and P is T − 16 − 16c bytes: the zero bytes fill it. \
padme(L) is L for L < 2; else with E = floor(log2 L), S = floor(log2 E) + 1 and mask = 2^(E − S) − 1, it is (L \
+ mask) with the low E − S bits cleared. A reader refuses a stream shorter than 16 + 16 + 8 bytes, a chunk \
that does not open, a stream that ends after a chunk that opened with the flag 0x00, a chunk after one that \
opened with 0x01, a file length past the end of P, and any byte after the file that is not zero; it can show \
the file as it decrypts. A preview is a blob of its own, encrypted the same way under a key of its own. In a \
case, file_key and nonce are base64url without padding; the file is plaintext_length bytes, byte i being i mod \
251; stream_length is T, stream_sha256 the SHA-256 of the stream in base64url without padding, and stream the \
whole stream when it is 4096 bytes or fewer. A case whose expect is refused is the stream of the case named in \
from, changed as change says: flip:<k> flips every bit of byte k, truncate:<k> keeps the first k bytes, \
swap:<a>,<b> exchanges sealed chunks a and b.";

const HEADER: usize = 16;
const TAG: usize = 16;
const CHUNK: usize = 65_536;
const SEALED: usize = CHUNK + TAG;
const INFO: &[u8] = b"flare blob v1";

const PROGRESSIVE_FORMAT: &str = "Progressive commitments (docs/guidelines/envelopes.md E12): an optional \
progressive_v1 field of a video/mp4 pointer, inside MLS beside the stream's key, digest and size; the server \
never sees it. It commits to the stream exactly as written, in groups of 16 sealed chunks: group 0 is bytes 0 \
to min(T, 16 + 16 × 65552) and so holds the 16-byte nonce; group j > 0 is bytes 16 + j × 16 × 65552 to min(T, \
16 + (j + 1) × 16 × 65552), end excluded. There are ceil(c / 16) groups for c sealed chunks, never an empty \
one. The field is the SHA-256 of each group's bytes, concatenated in order, as base64url without padding: \
32 × ceil(c / 16) bytes. A reader that does not know the field ignores it and checks the whole stream as \
before. A reader that uses it refuses a field of any other length for the pointer's T, or past a 100 MiB \
stream, and plays from it only once a group's hash matches and every chunk in it opens; a mismatch is a \
tampered stream, never a reason to drop back. In a case, the file is plaintext_length bytes, byte i being i \
mod 251, under the file_key and nonce of the stream cases; groups lists each group's bytes as start and end, \
end excluded, with its sha256 in base64url without padding.";

const GROUP: usize = 16 * SEALED;

/// The stream's length for a file of `n` bytes.
fn stream_length(n: usize) -> usize {
    let chunks = (8 + n).div_ceil(CHUNK).max(1);
    let mut length = padme((HEADER + 8 + n + TAG * chunks) as u64) as usize;
    while (1..=TAG).contains(&((length - HEADER) % SEALED)) {
        length = padme(length as u64 + 1) as usize;
    }
    length
}

fn cipher(file_key: &[u8], nonce: &[u8]) -> ChaCha20Poly1305 {
    let mut key = [0u8; 32];
    Hkdf::<Sha256>::new(Some(nonce), file_key)
        .expand(INFO, &mut key)
        .unwrap();
    ChaCha20Poly1305::new(&key.into())
}

/// Chunk `index`'s nonce: the index in 11 bytes, then the last-chunk flag.
fn chunk_nonce(index: usize, last: bool) -> Nonce {
    let mut nonce = [0u8; 12];
    nonce[3..11].copy_from_slice(&(index as u64).to_be_bytes());
    nonce[11] = u8::from(last);
    nonce.into()
}

fn encode(file_key: &[u8], nonce: &[u8], file: &[u8]) -> Vec<u8> {
    let length = stream_length(file.len());
    let chunks = (length - HEADER).div_ceil(SEALED);
    let mut plain = (file.len() as u64).to_be_bytes().to_vec();
    plain.extend_from_slice(file);
    plain.resize(length - HEADER - TAG * chunks, 0);
    let cipher = cipher(file_key, nonce);
    let mut stream = nonce.to_vec();
    for (index, chunk) in plain.chunks(CHUNK).enumerate() {
        let sealed = cipher
            .encrypt(&chunk_nonce(index, index + 1 == chunks), chunk)
            .unwrap();
        stream.extend_from_slice(&sealed);
    }
    assert_eq!(stream.len(), length);
    stream
}

/// The file, or `None` for a stream a reader refuses.
fn decode(file_key: &[u8], stream: &[u8]) -> Option<Vec<u8>> {
    if stream.len() < HEADER + TAG + 8 {
        return None;
    }
    let (nonce, sealed) = stream.split_at(HEADER);
    let cipher = cipher(file_key, nonce);
    let chunks: Vec<&[u8]> = sealed.chunks(SEALED).collect();
    let mut plain = Vec::new();
    for (index, chunk) in chunks.iter().enumerate() {
        // Each chunk opens only at its own place, and only the last as last.
        let opened = cipher.decrypt(&chunk_nonce(index, index + 1 == chunks.len()), *chunk);
        plain.extend(opened.ok()?);
    }
    let length = usize::try_from(u64::from_be_bytes(plain.get(..8)?.try_into().ok()?)).ok()?;
    let end = 8usize
        .checked_add(length)
        .filter(|end| *end <= plain.len())?;
    plain[end..]
        .iter()
        .all(|byte| *byte == 0)
        .then(|| plain[8..end].to_vec())
}

/// The file of a case: byte `i` is `i mod 251`.
fn file(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i % 251) as u8).collect()
}

fn file_key() -> Vec<u8> {
    (0..32).collect()
}

fn nonce() -> Vec<u8> {
    (0xa0..=0xaf).collect()
}

fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// `stream` changed as a refused case says.
fn changed(stream: &[u8], change: &str) -> Vec<u8> {
    let (how, at) = change.split_once(':').unwrap();
    let mut stream = stream.to_vec();
    match how {
        "flip" => stream[at.parse::<usize>().unwrap()] ^= 0xff,
        "truncate" => stream.truncate(at.parse().unwrap()),
        "swap" => {
            let (a, b) = at.split_once(',').unwrap();
            let span = |i: usize| HEADER + i * SEALED..HEADER + (i + 1) * SEALED;
            let (a, b) = (span(a.parse().unwrap()), span(b.parse().unwrap()));
            let first = stream[a.clone()].to_vec();
            let second = stream[b.clone()].to_vec();
            stream.splice(a, second);
            stream.splice(b, first);
        }
        _ => panic!("{change}"),
    }
    stream
}

fn blob_stream_vectors() -> Value {
    let ok = |name: &str, n: usize| {
        let stream = encode(&file_key(), &nonce(), &file(n));
        let mut case = json!({"name": name, "expect": "ok", "file_key": b64(&file_key()), "nonce": b64(&nonce()), "plaintext_length": n, "stream_length": stream.len(), "stream_sha256": b64(&Sha256::digest(&stream))});
        if stream.len() <= 4096 {
            case["stream"] = json!(b64(&stream));
        }
        case
    };
    let refused = |name: &str, from: &str, change: &str| json!({"name": name, "expect": "refused", "from": from, "change": change});
    json!({
        "format": BLOB_STREAM_FORMAT,
        "cases": [
            ok("empty", 0),
            ok("one_chunk", 100),
            ok("exactly_64_kib", 65_536),
            ok("two_chunks", 100_000),
            ok("three_chunks", 150_000),
            refused("tampered_chunk", "two_chunks", "flip:65578"),
            refused("truncated", "two_chunks", "truncate:65568"),
            refused("reordered", "three_chunks", "swap:0,1"),
        ],
        "progressive_v1": progressive_vectors(),
    })
}

/// Commitment cases: one group, a first group of exactly 16 chunks then a
/// group of one shorter last chunk, and three groups ending in a short one.
fn progressive_vectors() -> Value {
    let case = |name: &str, n: usize| {
        let stream = encode(&file_key(), &nonce(), &file(n));
        let chunks = (stream.len() - HEADER).div_ceil(SEALED);
        let mut groups = Vec::new();
        let mut field = Vec::new();
        for j in 0..chunks.div_ceil(16) {
            let start = if j == 0 { 0 } else { HEADER + j * GROUP };
            let end = stream.len().min(HEADER + (j + 1) * GROUP);
            let hash = Sha256::digest(&stream[start..end]);
            field.extend_from_slice(&hash);
            groups.push(json!({"start": start, "end": end, "sha256": b64(&hash)}));
        }
        json!({"name": name, "plaintext_length": n, "stream_length": stream.len(), "chunks": chunks, "groups": groups, "progressive_v1": b64(&field)})
    };
    json!({
        "format": PROGRESSIVE_FORMAT,
        "cases": [
            case("one_group", 150_000),
            case("sixteen_chunks_then_a_short_last", 1_050_000),
            case("three_groups", 2_200_000),
        ],
    })
}

fn contract() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../contracts")
        .join(FILE)
}

#[test]
fn blob_stream_vectors_are_current() {
    let made = blob_stream_vectors();
    if std::env::var_os("FLARE_WRITE_VECTORS").is_some() {
        let mut text = serde_json::to_string_pretty(&made).unwrap();
        text.push('\n');
        std::fs::write(contract(), text).unwrap();
    }
    let kept: Value = serde_json::from_str(&std::fs::read_to_string(contract()).unwrap()).unwrap();
    assert_eq!(kept, made, "contracts/{FILE} is not what this test makes");
}

#[tokio::test]
async fn blob_stream_vectors_hold() {
    let kept: Value = serde_json::from_str(&std::fs::read_to_string(contract()).unwrap()).unwrap();
    let cases = kept["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 8);
    let cell = TestCell::start().await;
    let group = TestGroup::create(&cell, &TestClient::new_account(&cell).await).await;
    let unb64 = |value: &Value| URL_SAFE_NO_PAD.decode(value.as_str().unwrap()).unwrap();
    let mut streams = std::collections::HashMap::new();
    for case in cases.iter().filter(|case| case["expect"] == "ok") {
        let name = case["name"].as_str().unwrap();
        let length = case["stream_length"].as_u64().unwrap();
        assert!(is_padme(length), "{name}");
        let n = case["plaintext_length"].as_u64().unwrap() as usize;
        let stream = encode(&unb64(&case["file_key"]), &unb64(&case["nonce"]), &file(n));
        assert_eq!(stream.len() as u64, length, "{name}");
        assert_eq!(
            b64(&Sha256::digest(&stream)),
            case["stream_sha256"],
            "{name}"
        );
        if let Some(kept) = case.get("stream") {
            assert_eq!(unb64(kept), stream, "{name}");
        }
        assert_eq!(decode(&file_key(), &stream), Some(file(n)), "{name}");

        let bearer = format!("Bearer {}", group.bearer());
        let start = Request::post("/v1/blobs")
            .header(header::AUTHORIZATION, &bearer)
            .header("flare-group", &group.group_id)
            .header("upload-length", length.to_string())
            .header("upload-complete", "?0");
        let started = cell.send(start.body(Body::empty()).unwrap()).await;
        assert_eq!(started.status, StatusCode::CREATED, "{name}");
        let upload = started.json();
        let piece = Request::patch(format!(
            "/v1/uploads/{}",
            upload["upload_id"].as_str().unwrap()
        ))
        .header("upload-offset", "0");
        let stored = cell
            .send(piece.body(Body::from(stream.clone())).unwrap())
            .await;
        assert_eq!(stored.status, StatusCode::NO_CONTENT, "{name}");
        let read = Request::get(format!("/v1/blobs/{}", upload["blob_id"].as_str().unwrap()))
            .header(header::AUTHORIZATION, &bearer)
            .header("flare-group", &group.group_id);
        let read = cell.send(read.body(Body::empty()).unwrap()).await;
        assert_eq!(read.status, StatusCode::OK, "{name}");
        assert_eq!(decode(&file_key(), &read.body), Some(file(n)), "{name}");
        streams.insert(name.to_owned(), stream);
    }
    for case in cases.iter().filter(|case| case["expect"] == "refused") {
        let from = &streams[case["from"].as_str().unwrap()];
        let stream = changed(from, case["change"].as_str().unwrap());
        assert_eq!(decode(&file_key(), &stream), None, "{}", case["name"]);
    }
}
