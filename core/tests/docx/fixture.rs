//! DOCX packages assembled at test time from the XML part files under
//! `tests/fixtures/docx/` with rawzip's writer, a tiny PNG built in code,
//! and the bombs and mutations made deterministically; no binary DOCX is
//! in git (docs/guidelines/text.md T7; docs/guidelines/envelopes.md
//! E1–E3; docs/guidelines/delivery.md D11–D13). A read here is timed by
//! its own work, this thread's CPU time, never by how busy the machine is.

use std::cell::RefCell;
use std::io::Write;
use std::time::Duration;

use flare_core::document::docx::{self, Docx, DocxError};
use flare_core::document::pdf::{PdfError, RandomRead};

/// The CPU time this thread has used: what a read costs, whatever else
/// the machine is running.
pub fn work() -> Duration {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is a valid timespec for the call to write.
    let read = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut now) };
    assert_eq!(read, 0, "this thread's CPU clock");
    Duration::new(
        u64::try_from(now.tv_sec).unwrap(),
        u32::try_from(now.tv_nsec).unwrap(),
    )
}

/// `docx::open` with a minute of [`work`] to spare: a test of what a read
/// produces, which a slow machine must not cut short. A test of the
/// deadline itself passes `docx::WALL_CLOCK` to [`open_within`].
pub fn open<R: RandomRead + ?Sized>(src: &R) -> Result<Docx, DocxError> {
    open_within(src, Duration::from_secs(60))
}

/// `docx::open` given `limit` of [`work`].
pub fn open_within<R: RandomRead + ?Sized>(src: &R, limit: Duration) -> Result<Docx, DocxError> {
    docx::open_timed(src, work, limit)
}

/// A read of `bytes` given time to spare, and the [`work`] it took: what a
/// test bounds another read's work by.
pub fn baseline(bytes: &[u8]) -> (Docx, Duration) {
    let started = work();
    let docx = open_within(bytes, Duration::from_secs(60)).unwrap();
    (docx, work() - started)
}

/// The least [`work`] of `runs` reads of `bytes`: a read's cost with the
/// least of what other threads add to it (shared caches, a busy core).
pub fn least(bytes: &[u8], runs: usize) -> (Docx, Duration) {
    let (mut docx, mut least) = baseline(bytes);
    for _ in 1..runs {
        let (again, took) = baseline(bytes);
        if took < least {
            (docx, least) = (again, took);
        }
    }
    (docx, least)
}

pub const CONTENT_TYPES: &str = include_str!("../fixtures/docx/content_types.xml");
pub const RELS: &str = include_str!("../fixtures/docx/rels.xml");
pub const DOCUMENT_RELS: &str = include_str!("../fixtures/docx/document_rels.xml");
pub const STYLES: &str = include_str!("../fixtures/docx/styles.xml");
pub const NUMBERING: &str = include_str!("../fixtures/docx/numbering.xml");
pub const FOOTNOTES: &str = include_str!("../fixtures/docx/footnotes.xml");
pub const DOCUMENT: &str = include_str!("../fixtures/docx/document.xml");
pub const STRICT: &str = include_str!("../fixtures/docx/strict.xml");
pub const OBJECTS: &str = include_str!("../fixtures/docx/objects.xml");

/// How a part is written.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Stored,
    Deflated,
}

/// A ZIP of `parts`, in order.
pub fn zip(parts: &[(&str, &[u8])], method: Method) -> Vec<u8> {
    let mut out = Vec::new();
    let mut archive = rawzip::ZipArchiveWriter::new(&mut out);
    for (name, bytes) in parts {
        let chosen = match method {
            Method::Stored => rawzip::CompressionMethod::STORE,
            Method::Deflated => rawzip::CompressionMethod::DEFLATE,
        };
        let (mut entry, config) = archive
            .new_file(name)
            .compression_method(chosen)
            .start()
            .unwrap();
        if method == Method::Deflated {
            let encoder =
                flate2::write::DeflateEncoder::new(&mut entry, flate2::Compression::default());
            let mut writer = config.wrap(encoder);
            writer.write_all(bytes).unwrap();
            let (encoder, descriptor) = writer.finish().unwrap();
            encoder.finish().unwrap();
            entry.finish(descriptor).unwrap();
        } else {
            let mut writer = config.wrap(&mut entry);
            writer.write_all(bytes).unwrap();
            let (_, descriptor) = writer.finish().unwrap();
            entry.finish(descriptor).unwrap();
        }
    }
    archive.finish().unwrap();
    out
}

/// A one-pixel red PNG, with its CRCs.
pub fn tiny_png() -> Vec<u8> {
    fn chunk(out: &mut Vec<u8>, kind: &[u8], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let mut body = kind.to_vec();
        body.extend_from_slice(data);
        out.extend_from_slice(&body);
        out.extend_from_slice(&rawzip::crc32(&body).to_be_bytes());
    }
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    chunk(&mut png, b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0]);
    let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    zlib.write_all(&[0, 255, 0, 0]).unwrap();
    chunk(&mut png, b"IDAT", &zlib.finish().unwrap());
    chunk(&mut png, b"IEND", &[]);
    png
}

/// The parts of a package around `document`, with or without notes.
pub fn parts(document: &str) -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("[Content_Types].xml", CONTENT_TYPES.as_bytes().to_vec()),
        ("_rels/.rels", RELS.as_bytes().to_vec()),
        ("word/document.xml", document.as_bytes().to_vec()),
        (
            "word/_rels/document.xml.rels",
            DOCUMENT_RELS.as_bytes().to_vec(),
        ),
        ("word/styles.xml", STYLES.as_bytes().to_vec()),
        ("word/numbering.xml", NUMBERING.as_bytes().to_vec()),
        ("word/footnotes.xml", FOOTNOTES.as_bytes().to_vec()),
        ("word/media/image1.png", tiny_png()),
    ]
}

pub fn package(parts: &[(&str, Vec<u8>)], method: Method) -> Vec<u8> {
    let borrowed: Vec<(&str, &[u8])> = parts.iter().map(|(n, b)| (*n, b.as_slice())).collect();
    zip(&borrowed, method)
}

/// The basic document: every kind the reader maps.
pub fn basic(method: Method) -> Vec<u8> {
    package(&parts(DOCUMENT), method)
}

/// A body of `blocks` inside the basic package's document element.
pub fn body(blocks: &str) -> String {
    format!(
        "<?xml version=\"1.0\"?><w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:body>{blocks}</w:body></w:document>"
    )
}

/// The basic package with its document replaced.
pub fn with_document(document: &str, method: Method) -> Vec<u8> {
    let mut parts = parts(DOCUMENT);
    parts[2].1 = document.as_bytes().to_vec();
    package(&parts, method)
}

/// The basic package with one part replaced.
pub fn with_part(name: &str, bytes: &[u8], method: Method) -> Vec<u8> {
    let mut parts = parts(DOCUMENT);
    if let Some(part) = parts.iter_mut().find(|(n, _)| *n == name) {
        part.1 = bytes.to_vec();
    }
    package(&parts, method)
}

/// Sets the central directory's uncompressed size of `name` to `size`.
pub fn declare_size(zip: &mut [u8], name: &str, size: u32) {
    let mut at = 0;
    while at + 46 <= zip.len() {
        if zip[at..at + 4] == [0x50, 0x4b, 0x01, 0x02] {
            let length = u16::from_le_bytes([zip[at + 28], zip[at + 29]]) as usize;
            if &zip[at + 46..at + 46 + length] == name.as_bytes() {
                zip[at + 24..at + 28].copy_from_slice(&size.to_le_bytes());
                return;
            }
        }
        at += 1;
    }
    panic!("no entry {name}");
}

/// The byte range of each entry's data. Its local header is the package's
/// own structure: the first one's signature is read to tell ZIP from CFB.
pub fn entry_ranges(zip: &[u8]) -> Vec<(String, u64, u64)> {
    let archive = rawzip::ZipArchive::from_slice(zip).unwrap();
    let mut entries = archive.entries();
    let mut out = Vec::new();
    while let Some(entry) = entries.next_entry().unwrap() {
        let name = String::from_utf8(entry.file_path().as_ref().to_vec()).unwrap();
        let found = archive.get_entry(entry.wayfinder()).unwrap();
        let (start, end) = found.compressed_data_range();
        out.push((name, start, end));
    }
    out
}

/// A source that records every range read from it.
pub struct Spy {
    pub bytes: Vec<u8>,
    pub reads: RefCell<Vec<(u64, u64)>>,
}

impl RandomRead for Spy {
    fn size(&self) -> u64 {
        self.bytes.len() as u64
    }

    fn read_at(&self, start: u64, out: &mut [u8]) -> Result<(), PdfError> {
        self.reads
            .borrow_mut()
            .push((start, start + out.len() as u64));
        self.bytes.as_slice().read_at(start, out)
    }
}

/// A small deterministic generator for mutations.
pub struct Seeded(pub u64);

impl Seeded {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}
