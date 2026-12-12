//! A DOCX's ZIP container, read in place over the verified file and never
//! extracted (docs/guidelines/text.md T7; docs/guidelines/envelopes.md
//! E1–E3; docs/guidelines/delivery.md D11–D13).
//!
//! rawzip checks the end record, the central directory and local headers;
//! the rest is ours. The end record is looked for in the last 64 KiB + 22
//! bytes; at most [`MAX_ENTRIES`] entries, as many as the end record says.
//! A name is UTF-8 of at most 512 bytes with no NUL, no leading `/`, no
//! backslash and no `..` segment, and unique ignoring case (OPC). Every
//! entry is stored or deflated and none is encrypted. Only the parts asked
//! for are read: each inflates to at most its cap, at most 100:1 past
//! 1 MiB, checked against its size and CRC, with no data overlapping a part
//! read before; the text parts together inflate to at most 64 MiB. A
//! CFB/OLE file (a password-protected DOCX or a legacy `.doc`) is
//! `Encrypted`.

use std::io::Read;

use flate2::read::DeflateDecoder;
use rawzip::{
    CompressionMethod, Crc32, ReaderAt, ZipArchive, ZipArchiveEntryWayfinder, ZipLocator,
    ZipVerification,
};
use zeroize::Zeroizing;

use super::{Budget, DocxError};
use crate::document::pdf::RandomRead;

/// A package has at most this many entries.
pub const MAX_ENTRIES: u64 = 2048;
/// An entry's name is at most this many bytes.
pub const MAX_NAME_BYTES: usize = 512;
/// The text parts together inflate to at most this many bytes.
pub const MAX_TEXT_TOTAL: usize = 64 << 20;
/// Past this many inflated bytes, a part inflates at most 100:1.
const RATIO_FLOOR: usize = 1 << 20;
const MAX_RATIO: u64 = 100;
/// The end record and the longest comment it may carry.
const EOCD_SEARCH: u64 = 64 * 1024 + 22;
const BUFFER: usize = 64 * 1024;
/// A local header's name and extra field, each at most 64 KiB.
const LOCAL_BUFFER: usize = 2 * 65_536;
const CFB: [u8; 4] = [0xD0, 0xCF, 0x11, 0xE0];

/// The verified file as rawzip and the decoder read it: every read, the
/// decoder's input refills included, reads the clock first, so no single
/// decoder call outlasts the deadline.
struct Source<'a> {
    src: &'a dyn RandomRead,
    budget: &'a Budget,
}

impl ReaderAt for Source<'_> {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
        self.budget
            .check()
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))?;
        let size = self.src.size();
        if offset >= size || buf.is_empty() {
            return Ok(0);
        }
        let len = buf
            .len()
            .min(usize::try_from(size - offset).unwrap_or(usize::MAX));
        self.src
            .read_at(offset, &mut buf[..len])
            .map_err(|_| std::io::Error::other("unreadable range"))?;
        Ok(len)
    }
}

/// A read that failed: out of time if the clock has run out, else broken.
fn failed(budget: &Budget) -> DocxError {
    budget.check().err().unwrap_or(DocxError::Malformed)
}

struct Entry {
    name: String,
    lower: String,
    way: ZipArchiveEntryWayfinder,
    deflated: bool,
}

/// Whether a part is text, counted against [`MAX_TEXT_TOTAL`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Count {
    Text,
    Binary,
}

/// An opened package: its entries, and the data ranges read so far.
pub(super) struct Zip<'a> {
    archive: ZipArchive<Source<'a>>,
    entries: Vec<Entry>,
    budget: &'a Budget,
    read: Vec<(usize, u64, u64)>,
    text: usize,
}

impl<'a> Zip<'a> {
    pub fn open(src: &'a dyn RandomRead, budget: &'a Budget) -> Result<Self, DocxError> {
        let size = src.size();
        let mut head = [0u8; 4];
        if size >= 4 {
            src.read_at(0, &mut head)
                .map_err(|_| DocxError::Malformed)?;
            if head == CFB {
                return Err(DocxError::Encrypted);
            }
        }
        // The end record's search and the directory walk can read stored
        // plaintext: the buffer is wiped when it goes.
        let mut buffer = Zeroizing::new(vec![0u8; BUFFER]);
        let archive = ZipLocator::new()
            .max_search_space(EOCD_SEARCH)
            .locate_in_reader(Source { src, budget }, &mut buffer[..], size)
            .map_err(|_| failed(budget))?;
        let declared = archive.entries_hint();
        if declared > MAX_ENTRIES {
            return Err(DocxError::TooLarge);
        }
        let mut entries: Vec<Entry> = Vec::new();
        let mut walk = archive.entries(&mut buffer);
        while let Some(record) = walk.next_entry().map_err(|_| failed(budget))? {
            budget.step()?;
            if entries.len() as u64 >= declared {
                return Err(DocxError::Malformed);
            }
            let name = name_of(record.file_path().as_ref())?;
            let flags = record.flags();
            if flags.is_encrypted() || flags.has_strong_encryption() {
                return Err(DocxError::Malformed);
            }
            let method = record.compression_method();
            let deflated = match method {
                CompressionMethod::STORE => false,
                CompressionMethod::DEFLATE => true,
                _ => return Err(DocxError::Malformed),
            };
            let lower = name.to_lowercase();
            if entries.iter().any(|entry| entry.lower == lower) {
                return Err(DocxError::Malformed);
            }
            entries.push(Entry {
                name,
                lower,
                way: record.wayfinder(),
                deflated,
            });
        }
        if entries.len() as u64 != declared {
            return Err(DocxError::Malformed);
        }
        Ok(Self {
            archive,
            entries,
            budget,
            read: Vec::new(),
            text: 0,
        })
    }

    /// Every entry's name, as written.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|entry| entry.name.as_str())
    }

    fn find(&self, name: &str) -> Option<usize> {
        let lower = name.to_lowercase();
        self.entries.iter().position(|entry| entry.lower == lower)
    }

    /// The part named `name`, whole and checked, or `None` when the
    /// package has none; over `cap` it is too large.
    pub fn part(
        &mut self,
        name: &str,
        cap: usize,
        count: Count,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, DocxError> {
        let Some(at) = self.find(name) else {
            return Ok(None);
        };
        let declared = self.entries[at].way.uncompressed_size_hint();
        if declared > cap as u64 {
            return Err(DocxError::TooLarge);
        }
        if count == Count::Text && self.text + declared as usize > MAX_TEXT_TOTAL {
            return Err(DocxError::TooLarge);
        }
        let out = self.inflate(at, declared as usize, true)?;
        if count == Count::Text {
            self.text += out.len();
        }
        Ok(Some(out))
    }

    /// At most the first `limit` bytes of the part named `name`, unchecked
    /// against its CRC (only the whole part can be); `None` when absent.
    pub fn prefix(
        &mut self,
        name: &str,
        cap: usize,
        limit: usize,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, DocxError> {
        let Some(at) = self.find(name) else {
            return Ok(None);
        };
        let declared = self.entries[at].way.uncompressed_size_hint();
        if declared > cap as u64 {
            return Err(DocxError::TooLarge);
        }
        self.inflate(at, (declared as usize).min(limit), false)
            .map(Some)
    }

    /// Inflates entry `at` to `want` bytes: all of it, checked against its
    /// size and CRC and its compressed data consumed exactly, when `whole`;
    /// else just that prefix. The local header must name the entry, its
    /// method and no encryption as the directory does; the clock is read at
    /// every block, and past 1 MiB the output is at most 100 times the
    /// compressed bytes the decoder actually consumed.
    fn inflate(
        &mut self,
        at: usize,
        want: usize,
        whole: bool,
    ) -> Result<Zeroizing<Vec<u8>>, DocxError> {
        let entry = &self.entries[at];
        let found = self
            .archive
            .get_entry(entry.way)
            .map_err(|_| failed(self.budget))?;
        let mut local = Zeroizing::new(vec![0u8; LOCAL_BUFFER]);
        let header = found
            .local_header(&mut local[..])
            .map_err(|_| failed(self.budget))?;
        let method = header.compression_method();
        let flags = header.flags();
        if header.file_path().as_ref() != entry.name.as_bytes()
            || flags.is_encrypted()
            || flags.has_strong_encryption()
            || !matches!(
                (method, entry.deflated),
                (CompressionMethod::STORE, false) | (CompressionMethod::DEFLATE, true)
            )
        {
            return Err(DocxError::Malformed);
        }
        let (start, end) = found.compressed_data_range();
        if end > self.archive.get_ref().src.size() {
            return Err(DocxError::Malformed);
        }
        if self
            .read
            .iter()
            .any(|&(other, from, to)| other != at && start < to && from < end)
        {
            return Err(DocxError::Malformed);
        }
        if !self.read.iter().any(|&(other, ..)| other == at) {
            self.read.push((at, start, end));
        }
        let packed = end - start;
        let claimed = found.reader().claim_verifier();
        let mut pump = Pump {
            out: Zeroizing::new(Vec::with_capacity(want)),
            block: Zeroizing::new(vec![0u8; BUFFER]),
            crc: Crc32::new(),
            want,
            whole,
            budget: self.budget,
        };
        let consumed = if entry.deflated {
            let mut decoder = DeflateDecoder::new(found.reader());
            pump.run(&mut decoder, |decoder| Some(decoder.total_in()))?;
            decoder.total_in()
        } else {
            pump.run(&mut found.reader(), |_| None)?;
            pump.out.len() as u64
        };
        if whole {
            let read = ZipVerification {
                crc: pump.crc.checksum(),
                uncompressed_size: pump.out.len() as u64,
            };
            if pump.out.len() != want || consumed != packed || claimed.valid(read).is_err() {
                return Err(DocxError::Malformed);
            }
        }
        Ok(pump.out)
    }
}

/// One part's output as it inflates.
struct Pump<'b> {
    out: Zeroizing<Vec<u8>>,
    block: Zeroizing<Vec<u8>>,
    crc: Crc32,
    want: usize,
    whole: bool,
    budget: &'b Budget,
}

impl Pump<'_> {
    /// Reads `reader` to its end, or to `want` bytes for a prefix; `input`
    /// is the compressed bytes consumed so far, `None` when stored.
    fn run<R: Read>(
        &mut self,
        reader: &mut R,
        input: impl Fn(&R) -> Option<u64>,
    ) -> Result<(), DocxError> {
        loop {
            self.budget.check()?;
            let room = if self.whole {
                BUFFER
            } else {
                (self.want - self.out.len()).min(BUFFER)
            };
            if room == 0 {
                return Ok(());
            }
            let read = reader
                .read(&mut self.block[..room])
                .map_err(|_| failed(self.budget))?;
            if read == 0 {
                return Ok(());
            }
            if self.out.len() + read > self.want {
                return Err(DocxError::Malformed);
            }
            self.crc.update(&self.block[..read]);
            self.out.extend_from_slice(&self.block[..read]);
            if self.out.len() > RATIO_FLOOR
                && input(reader)
                    .is_some_and(|input| self.out.len() as u64 > input.saturating_mul(MAX_RATIO))
            {
                return Err(DocxError::TooLarge);
            }
        }
    }
}

/// An entry's name, checked: UTF-8 of at most 512 bytes, no NUL, no leading
/// `/`, no backslash and no `..` segment.
fn name_of(raw: &[u8]) -> Result<String, DocxError> {
    let name = std::str::from_utf8(raw).map_err(|_| DocxError::Malformed)?;
    if name.is_empty()
        || name.len() > MAX_NAME_BYTES
        || name.contains(['\0', '\\'])
        || name.starts_with('/')
        || name.split('/').any(|segment| segment == "..")
    {
        return Err(DocxError::Malformed);
    }
    Ok(name.to_owned())
}

#[cfg(test)]
pub(super) fn check_name(raw: &[u8]) -> bool {
    name_of(raw).is_ok()
}
