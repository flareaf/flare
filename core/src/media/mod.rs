//! Encrypted message attachments and the durable local sender (delivery.md
//! D11–D13; envelopes.md E2–E3; wireframes 9.2–9.3).

pub(crate) mod cache_access;
pub(crate) mod download;
pub(crate) mod fetch;
mod forward;
pub(crate) mod gallery;
pub(crate) mod index;
pub(crate) mod intake;
mod intake_api;
pub(crate) mod outcome;
pub(crate) mod photos;
pub(crate) mod prefs;
// Verified-prefix video (app.md F8; envelopes.md E12): its build only.
#[cfg(feature = "progressive-video")]
pub(crate) mod progressive;
pub(crate) mod receive;
pub(crate) mod send;
pub(crate) mod source;
pub(crate) mod storage;
pub mod strip;
mod worker;

pub(crate) use intake_api::clean_file_name;

/// The raster formats drawn as pictures, as an SQL list: the index files
/// every other `image/` type with Files (intake_api.rs checks the list
/// against its own; app/src/media/labels.ts keeps the same).
macro_rules! raster_sql {
    () => {
        "'image/jpeg', 'image/png', 'image/gif', 'image/webp', 'image/heic', 'image/heif', 'image/avif'"
    };
}
pub use outcome::MediaMeta;
pub(crate) use raster_sql;
pub use source::MediaSource;

pub const MAX_SEALED: u64 = 100 * 1024 * 1024;
const MAX_THUMBNAIL: usize = 2048;
/// A PDF pointer's cover is at most this many base64url characters, so ten
/// fit a message beside its caption (envelopes.md E10, delivery.md D21).
pub(crate) const MAX_COVER: usize = 12_288;
const MAX_WAVEFORM: usize = 512;
pub(crate) const MAX_FILES: usize = 10;
