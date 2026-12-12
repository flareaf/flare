//! Device-only storage, download and playback preference outcomes (wireframe
//! 9.8; docs/guidelines/app.md F3, F6).

use serde::{Deserialize, Serialize};
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageChat {
    pub chat_id: String,
    pub name: Option<String>,
    pub total: u64,
    pub visual: u64,
    pub other: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum StorageUsage {
    Ok {
        total: u64,
        visual: u64,
        other: u64,
        store: u64,
        chats: Vec<StorageChat>,
    },
    MediaOff,
    Failed,
}

/// What downloads by itself on one kind of network. GIFs are photos; audio
/// without a waveform is a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadPrefs {
    pub photo: bool,
    pub voice: bool,
    pub video: bool,
    pub file: bool,
}

/// The device's media rules. Download rules decide which bytes are fetched;
/// the two autoplay choices only let a fully cached GIF or video move muted
/// on its own, and never fetch, unmute or play a voice note.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaPrefs {
    pub wifi: DownloadPrefs,
    pub cellular: DownloadPrefs,
    pub keep_days: u16,
    pub autoplay_gif: bool,
    pub autoplay_video: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum MediaPrefsResult {
    Ok { prefs: MediaPrefs },
    Invalid,
    MediaOff,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ClearMedia {
    Cleared { bytes: u64 },
    NotFound,
    MediaOff,
    Failed,
}
