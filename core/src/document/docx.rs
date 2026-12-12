//! A Word document read on this device into the reader's pages: headings,
//! emphasis, lists with their markers, tables, embedded pictures and notes,
//! parsed natively from the verified cached file (docs/guidelines/text.md
//! T7; docs/guidelines/envelopes.md E1–E3; docs/guidelines/delivery.md
//! D11–D13).
//!
//! Nothing in the file runs and nothing outside it is fetched: macros,
//! objects, ActiveX, fields, linked images, templates and external
//! targets other than a hyperlink's address are never read. The parse is
//! bounded by the ZIP and XML caps of `zip.rs` and `xml.rs`, the part caps
//! here and a two-second clock read every 4096 XML events and every inflate
//! block; run it off the async runtime. Nothing it reads is kept past the
//! call, and no server ever sees or converts the file.

use std::cell::Cell;
use std::time::{Duration, Instant};

use serde::Serialize;

use super::OutlineEntry;
use super::pages::fed::Feeder;
use super::pdf::{PdfError, RandomRead};

mod body;
mod images;
mod numbering;
mod package;
mod plain;
mod runs;
mod styles;
mod table;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_review;
mod xml;
mod zip;

pub use super::pages::fed::{FedLink as DocxLink, FedPage as DocxPage};
pub use images::{DocxImage, image};
pub use plain::plain;

/// The main part inflates to at most this many bytes.
pub const MAX_MAIN_PART: usize = 32 << 20;
/// Footnotes and endnotes inflate to at most this many bytes each.
pub const MAX_NOTES_PART: usize = 8 << 20;
/// The time one read may take.
pub const WALL_CLOCK: Duration = Duration::from_secs(2);
/// The clock is read every this many steps.
const CHECK_EVERY: u32 = 4096;

/// Why a DOCX cannot be shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocxError {
    /// Not a WordprocessingML package, or broken.
    Malformed,
    /// A CFB/OLE file: password-protected, or a legacy `.doc`.
    Encrypted,
    /// Over a cap.
    TooLarge,
    /// Out of time.
    Timeout,
}

/// What the reader says about a document beside its pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Notice {
    /// Shown with insertions kept and deletions left out.
    TrackedChanges,
    /// It has comments, not drawn.
    Comments,
    /// It carries macros, never run.
    Macros,
    /// Objects, charts, equations or embedded content are not shown.
    Omitted,
    /// Past the last page the rest is not shown.
    Truncated,
}

/// A parsed document: its pages and what the reader says about it.
#[derive(Clone, Debug)]
pub struct Docx {
    /// The first Title or Heading 1, else none.
    pub title: Option<String>,
    pub pages: Vec<DocxPage>,
    pub outline: Vec<OutlineEntry>,
    pub notices: Vec<Notice>,
    /// The embedded pictures shown, by part name, in document order.
    images: Vec<String>,
}

impl Docx {
    /// How many pictures the pages name.
    pub fn image_count(&self) -> usize {
        self.images.len()
    }
}

/// The clock and step count of one read.
pub(crate) struct Budget {
    deadline: Deadline,
    steps: Cell<u32>,
}

/// When a read must be done: on this device's monotonic clock, or in tests
/// on a clock the test supplies (elapsed time from any origin), so a test
/// can time a read by its own work instead of by the machine's load.
#[derive(Clone, Copy)]
pub(crate) enum Deadline {
    At(Instant),
    #[cfg(any(test, feature = "test-clock"))]
    On {
        now: fn() -> Duration,
        at: Duration,
    },
}

impl Deadline {
    pub fn passed(self) -> bool {
        match self {
            Self::At(at) => Instant::now() > at,
            #[cfg(any(test, feature = "test-clock"))]
            Self::On { now, at } => now() > at,
        }
    }
}

impl Budget {
    fn new(clock: Duration) -> Self {
        Self::until(Deadline::At(Instant::now() + clock))
    }

    /// `limit` on the clock `now` reads.
    #[cfg(feature = "test-clock")]
    fn on(now: fn() -> Duration, limit: Duration) -> Self {
        Self::until(Deadline::On {
            now,
            at: now() + limit,
        })
    }

    fn until(deadline: Deadline) -> Self {
        Self {
            deadline,
            steps: Cell::new(0),
        }
    }

    /// One step of work; every [`CHECK_EVERY`] reads the clock.
    pub fn step(&self) -> Result<(), DocxError> {
        let steps = self.steps.get().wrapping_add(1);
        self.steps.set(steps);
        if steps.is_multiple_of(CHECK_EVERY) {
            return self.check();
        }
        Ok(())
    }

    /// When the read must be done.
    pub fn deadline(&self) -> Deadline {
        self.deadline
    }

    pub fn check(&self) -> Result<(), DocxError> {
        if self.deadline.passed() {
            return Err(DocxError::Timeout);
        }
        Ok(())
    }
}

/// A borrowed source of any size, as one trait object.
struct Borrowed<'a, R: RandomRead + ?Sized>(&'a R);

impl<R: RandomRead + ?Sized> RandomRead for Borrowed<'_, R> {
    fn size(&self) -> u64 {
        self.0.size()
    }

    fn read_at(&self, start: u64, out: &mut [u8]) -> Result<(), PdfError> {
        self.0.read_at(start, out)
    }
}

/// The document's pages, under the default bounds.
pub fn open<R: RandomRead + ?Sized>(src: &R) -> Result<Docx, DocxError> {
    read(&Borrowed(src), &Budget::new(WALL_CLOCK))
}

/// [`open`] given `limit` on the clock `now` reads (elapsed time from any
/// origin) instead of [`WALL_CLOCK`] on this device's.
#[cfg(feature = "test-clock")]
pub fn open_timed<R: RandomRead + ?Sized>(
    src: &R,
    now: fn() -> Duration,
    limit: Duration,
) -> Result<Docx, DocxError> {
    read(&Borrowed(src), &Budget::on(now, limit))
}

/// The whole read over `src` within `budget`.
fn read(src: &dyn RandomRead, budget: &Budget) -> Result<Docx, DocxError> {
    let mut zip = zip::Zip::open(src, budget)?;
    let package = package::Package::read(&mut zip, budget)?;
    let styles = styles::Styles::read(&mut zip, &package, budget)?;
    let numbering = numbering::Numbering::read(&mut zip, &package, budget)?;
    let mut feeder = Feeder::until(budget.deadline());
    let mut walker = body::Walker::new(&mut zip, &package, &styles, numbering, budget);
    walker.notes()?;
    walker.body(&mut feeder)?;
    walker.cited(&mut feeder)?;
    let (flags, images) = walker.finish();
    let (pages, outline, truncated) = feeder.finish();
    budget.check()?;
    let notices = [
        (flags.tracked, Notice::TrackedChanges),
        (
            flags.comments || package.has(package::PartKind::Comments),
            Notice::Comments,
        ),
        (package.macros, Notice::Macros),
        (flags.omitted, Notice::Omitted),
        (truncated, Notice::Truncated),
    ]
    .into_iter()
    .filter_map(|(present, notice)| present.then_some(notice))
    .collect();
    let title = outline
        .iter()
        .find(|entry| entry.level == 1)
        .map(|entry| entry.text.clone());
    Ok(Docx {
        title,
        pages,
        outline,
        notices,
        images,
    })
}
