//! What core knows of a PDF before any renderer opens it: whether it
//! parses, how many pages it has, whether it is encrypted, and the web
//! addresses of a page's link annotations (docs/guidelines/envelopes.md
//! E10; docs/guidelines/text.md T4, T6; docs/guidelines/app.md F2).
//!
//! It is a hand-written reader so its bounds are ours: no PDF crate and no
//! cryptography, Flate through `miniz_oxide` alone. Every call is bounded
//! by the caps below, by the bytes its streams decode together, by fuel
//! that makes tests deterministic and by a wall clock read as work is done
//! and once more before it answers. An encrypted file is only detected,
//! never decrypted, and nothing it holds is kept past the call.

use std::time::Duration;

use crate::media::MediaSource;

mod decode;
mod fonts;
mod glyphs;
mod info;
mod lexer;
mod objstm;
mod pages;
mod reader;
mod recover;
mod strings;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_bounds;
#[cfg(test)]
mod tests_trust;
mod text;
mod xref;

pub use info::PdfInfo;
pub use pages::{PdfLink, page_count, page_links};
pub use text::{MAX_DOCUMENT_TEXT, PdfText, extract_text};

/// A PDF with more pages than this is too large to show.
pub const MAX_PDF_PAGES: u32 = 2000;
/// At most this many objects in a cross-reference or a recovery scan.
pub const MAX_OBJECTS: u32 = 500_000;
/// Arrays and dictionaries nest at most this deep, as does the page tree.
pub const MAX_DEPTH: usize = 64;
/// One stream inflates to at most this many bytes.
pub const MAX_INFLATED: usize = 64 * 1024 * 1024;
/// Every stream one call decodes inflates to at most this many bytes
/// together.
pub const MAX_DECODED: usize = 64 * 1024 * 1024;
/// A page yields at most this many link addresses.
pub const MAX_LINKS_PER_PAGE: usize = 200;
/// A link address longer than this many bytes is no link.
pub const MAX_LINK_BYTES: usize = 2048;
/// The work one call may do, in lexer steps.
const FUEL: u64 = 64 * 1024 * 1024;
/// The time one call may take, whatever fuel is left.
const WALL_CLOCK: Duration = Duration::from_secs(2);

/// A file read at any offset: the verified cache, a local file or memory.
pub trait RandomRead {
    /// The file's length in bytes.
    fn size(&self) -> u64;
    /// Fills `out` from `start`; an unreadable or tampered range is an error.
    fn read_at(&self, start: u64, out: &mut [u8]) -> Result<(), PdfError>;
}

impl RandomRead for [u8] {
    fn size(&self) -> u64 {
        self.len() as u64
    }

    fn read_at(&self, start: u64, out: &mut [u8]) -> Result<(), PdfError> {
        let start = usize::try_from(start).map_err(|_| PdfError::Malformed)?;
        let end = start.checked_add(out.len()).ok_or(PdfError::Malformed)?;
        out.copy_from_slice(self.get(start..end).ok_or(PdfError::Malformed)?);
        Ok(())
    }
}

impl RandomRead for std::fs::File {
    fn size(&self) -> u64 {
        self.metadata().map_or(0, |meta| meta.len())
    }

    fn read_at(&self, start: u64, out: &mut [u8]) -> Result<(), PdfError> {
        use std::io::{Read, Seek, SeekFrom};
        let mut file = self;
        file.seek(SeekFrom::Start(start))
            .and_then(|_| file.read_exact(out))
            .map_err(|_| PdfError::Malformed)
    }
}

impl RandomRead for MediaSource {
    fn size(&self) -> u64 {
        self.plain_len
    }

    fn read_at(&self, start: u64, out: &mut [u8]) -> Result<(), PdfError> {
        if out.is_empty() {
            return Ok(());
        }
        let end = start + out.len() as u64 - 1;
        let plain = zeroize::Zeroizing::new(
            self.read_range(start, end)
                .map_err(|_| PdfError::Malformed)?,
        );
        out.copy_from_slice(plain.get(..out.len()).ok_or(PdfError::Malformed)?);
        Ok(())
    }
}

/// What a readable PDF is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PdfFacts {
    /// Its pages, counted as the leaves of its page tree.
    pub pages: u32,
    /// It names an encryption dictionary: never decrypted, never rendered.
    pub protected: bool,
}

/// Why a PDF cannot be shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PdfError {
    /// Not a PDF, or broken past recovery.
    Malformed,
    /// Encrypted, and its pages cannot be counted without decrypting.
    Encrypted,
    /// Over a cap: pages, objects, a stream or the file itself.
    TooLarge,
    /// Out of fuel or time.
    Timeout,
}

/// The bounds of one call; tests lower the fuel to make it deterministic.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Limits {
    pub fuel: u64,
    pub clock: Duration,
    /// One stream inflates to at most this many bytes.
    pub inflated: usize,
    /// Every stream of the call inflates to at most this many together.
    pub decoded: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            fuel: FUEL,
            clock: WALL_CLOCK,
            inflated: MAX_INFLATED,
            decoded: MAX_DECODED,
        }
    }
}

/// A borrowed source of any size, so the reader holds one trait object.
struct Borrowed<'a, R: RandomRead + ?Sized>(&'a R);

impl<R: RandomRead + ?Sized> RandomRead for Borrowed<'_, R> {
    fn size(&self) -> u64 {
        self.0.size()
    }

    fn read_at(&self, start: u64, out: &mut [u8]) -> Result<(), PdfError> {
        self.0.read_at(start, out)
    }
}

/// The facts of a PDF, under the default bounds. Run it off the async
/// runtime: it reads and inflates for up to two seconds.
pub fn inspect<R: RandomRead + ?Sized>(src: &R) -> Result<PdfFacts, PdfError> {
    inspect_with(src, Limits::default())
}

pub(crate) fn inspect_with<R: RandomRead + ?Sized>(
    src: &R,
    limits: Limits,
) -> Result<PdfFacts, PdfError> {
    let src = Borrowed(src);
    let mut doc = reader::Doc::new(&src, limits)?;
    match count(&mut doc) {
        Ok(pages) => Ok(PdfFacts {
            pages,
            protected: doc.protected(),
        }),
        // Encryption seen before the read failed, at a cap or the clock
        // too, keeps the file protected: never drawn, never covered.
        Err(_) if doc.protected() => Err(PdfError::Encrypted),
        Err(error) => Err(error),
    }
}

fn count(doc: &mut reader::Doc<'_>) -> Result<u32, PdfError> {
    doc.index()?;
    let pages = doc.retrying(|doc| pages::count(doc))?;
    doc.budget.check()?;
    Ok(pages)
}
