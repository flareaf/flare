//! An agent's file is sealed once, streamed from its source into a staged
//! ciphertext file; SQLCipher keeps its key, digest and description, and
//! the pointer it is sent with is built from them (ARCHITECTURE.md §6;
//! docs/guidelines/envelopes.md E2; delivery.md D11–D13).

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, SystemTime};

use rusqlite::Connection;
use serde_json::json;
use zeroize::Zeroizing;

use crate::agents::held_preview::FileDraft;
use crate::agents::host::{HostError, HostSource};
use crate::blob::BlobError;
use crate::blob::crypto::{Sealed, seal_reader_to_file};
use crate::codec::b64url;
use crate::content::{Attachment, Media};
use crate::document::pdf;
use crate::store::chats::Chat;
use crate::store::host_files::{self, MAX_UNSETTLED, Payload, Phase, Scope, staged, sync_dir};
use crate::store::{StoreError, agent_self};

/// A staged file still being written is newer than this; an older one is
/// what a stopped process left.
const SEALING: Duration = Duration::from_secs(600);

/// Drafts being sealed, by staging directory. With the staged rows they
/// are what [`MAX_UNSETTLED`] counts.
static IN_FLIGHT: LazyLock<Mutex<HashMap<PathBuf, u64>>> = LazyLock::new(Mutex::default);

/// One unsettled draft's place, taken before its source is read. Dropped,
/// by any return or a cancelled call, it is given back and an unpublished
/// `.sealing` file is removed.
pub(in crate::agents::host) struct Slot {
    dir: PathBuf,
    id: String,
}

impl Slot {
    /// Under the session lock, so no other call counts at the same time:
    /// `None` when as many drafts are staged or sealing as may be.
    pub(in crate::agents::host) fn take(
        conn: &Connection,
        dir: &Path,
        id: &str,
    ) -> Result<Option<Self>, StoreError> {
        let staged = host_files::count(conn)?;
        let mut sealing = IN_FLIGHT.lock().map_err(|_| StoreError::Db)?;
        let count = sealing.entry(dir.to_owned()).or_default();
        if staged.saturating_add(*count) >= MAX_UNSETTLED {
            return Ok(None);
        }
        *count += 1;
        Ok(Some(Self {
            dir: dir.to_owned(),
            id: id.to_owned(),
        }))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(path) = sealing(&self.dir, &self.id) {
            let _ = fs::remove_file(path);
        }
        if let Ok(mut sealing) = IN_FLIGHT.lock()
            && let Some(count) = sealing.get_mut(&self.dir)
        {
            *count = count.saturating_sub(1);
            if *count == 0 {
                sealing.remove(&self.dir);
            }
        }
    }
}

pub(in crate::agents::host) struct Draft {
    pub(in crate::agents::host) description: FileDraft,
    pub(in crate::agents::host) sealed: Sealed,
    pub(in crate::agents::host) text_format: Option<u8>,
    pub(in crate::agents::host) document: Option<String>,
    /// The message this file answers, in its conversation.
    pub(in crate::agents::host) reply_to: Option<String>,
}

/// The sealed file a draft is sent as, and its caption's grammar.
pub(crate) struct Pointer {
    pub media: Media,
    pub text_format: Option<u8>,
}

fn sealing(dir: &Path, id: &str) -> Option<PathBuf> {
    staged(dir, id).map(|path| path.with_extension("sealing"))
}

/// On the blocking thread, before sealing: a PDF's pages, as core counts
/// any sender's (envelopes.md E10). A protected, unreadable or oversized
/// file has none and is sent anyway; nothing is decrypted. A file source
/// is read again from its start.
pub(in crate::agents::host) fn pdf_pages(source: &mut HostSource, media_type: &str) -> Option<u64> {
    if !media_type.eq_ignore_ascii_case("application/pdf") {
        return None;
    }
    let facts = match source {
        HostSource::File(file, _) => {
            let facts = pdf::inspect(&*file);
            file.seek(SeekFrom::Start(0)).ok()?;
            facts
        }
        HostSource::Bytes(bytes) => pdf::inspect(bytes.as_slice()),
    };
    facts
        .ok()
        .filter(|facts| !facts.protected)
        .map(|facts| u64::from(facts.pages))
}

/// On a blocking thread: seal `source` into `<id>.sealing` beside the staged
/// files, reading it exactly once, and make it durable. A file that grows
/// or shrinks meanwhile is refused; nothing is left behind on any error.
pub(in crate::agents::host) fn seal(slot: &Slot, source: HostSource) -> Result<Sealed, HostError> {
    let path = sealing(&slot.dir, &slot.id).ok_or(HostError::Unavailable)?;
    create_private_dir(&slot.dir).map_err(|_| HostError::Unavailable)?;
    let result = match source {
        HostSource::File(file, size) => seal_reader_to_file(file, size, &path),
        HostSource::Bytes(bytes) => {
            let bytes = Zeroizing::new(bytes);
            seal_reader_to_file(bytes.as_slice(), bytes.len() as u64, &path)
        }
    };
    let sealed = result.map_err(|error| match error {
        BlobError::Tampered => HostError::FileRefused,
        _ => HostError::Unavailable,
    })?;
    // Flushed through a handle that may write: Windows refuses to flush a
    // read-only one (FlushFileBuffers).
    OpenOptions::new()
        .write(true)
        .open(&path)
        .and_then(|file| file.sync_all())
        .map_err(|_| HostError::Unavailable)?;
    Ok(sealed)
}

/// In the staging transaction, before it commits: the sealed file becomes
/// the draft's, and its new name is on disk before the row is.
pub(in crate::agents::host) fn publish(dir: &Path, id: &str) -> Result<(), StoreError> {
    let (Some(from), Some(to)) = (sealing(dir, id), staged(dir, id)) else {
        return Err(StoreError::Db);
    };
    fs::rename(from, to).map_err(|_| StoreError::Db)?;
    sync_dir(dir).map_err(|_| StoreError::Db)
}

pub(in crate::agents::host) fn stage(
    conn: &Connection,
    id: &str,
    chat: &Chat,
    floor: i64,
    draft: &Draft,
    phase: Phase,
) -> Result<(), StoreError> {
    let host = agent_self::get(conn)?.ok_or(StoreError::Db)?;
    let scope = Scope {
        chat_id: chat.id.clone(),
        room: chat.mls_group_id.clone(),
        group_id: chat.group_id.clone().ok_or(StoreError::Db)?,
        agent_key: crate::credential::read(&host.envelope)
            .map_err(|_| StoreError::Db)?
            .subject_key,
        floor,
    };
    let preview = serde_json::to_string(&draft.description).map_err(|_| StoreError::Db)?;
    host_files::insert(
        conn,
        id,
        &scope,
        &host_files::Draft {
            phase,
            preview: &preview,
            sealed: &draft.sealed,
            text_format: draft.text_format,
            document: draft.document.as_deref(),
            reply_to: draft.reply_to.as_deref(),
        },
    )
}

/// Under the session lock, before a turn: inline legacy ciphertext moves
/// to staged files, and a staged file no draft names is removed.
pub(in crate::agents::host) fn sweep(conn: &Connection, dir: &Path) -> Result<(), StoreError> {
    host_files::upgrade_inline(conn, dir)?;
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(());
    };
    let ids = host_files::ids(conn)?;
    for entry in entries.flatten() {
        let path = entry.path();
        let orphan = match path.extension().and_then(|ext| ext.to_str()) {
            Some("sealed") => path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .is_none_or(|stem| !ids.iter().any(|id| id == stem)),
            Some("sealing") => stale(&entry),
            _ => false,
        };
        if orphan && entry.file_type().is_ok_and(|kind| kind.is_file()) {
            let _ = fs::remove_file(path);
        }
    }
    Ok(())
}

fn stale(entry: &fs::DirEntry) -> bool {
    entry
        .metadata()
        .and_then(|meta| meta.modified())
        .is_ok_and(|at| {
            SystemTime::now()
                .duration_since(at)
                .is_ok_and(|age| age > SEALING)
        })
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;

        builder.mode(0o700);
    }
    builder.create(dir)
}

/// The staged ciphertext, opened only when it is exactly the sealed length.
pub(super) fn staged_file(dir: &Path, id: &str, total: u64) -> Result<PathBuf, BlobError> {
    let path = staged(dir, id).ok_or(BlobError::Tampered)?;
    let file = OpenOptions::new()
        .read(true)
        .open(&path)
        .map_err(|_| BlobError::Gone)?;
    let len = File::metadata(&file).map_err(|_| BlobError::Io)?.len();
    (len == total).then_some(path).ok_or(BlobError::Tampered)
}

/// The pointer for `blob_id`: the draft's own name, type, size, caption
/// and format, its key and digest, and its document meta as written.
pub(super) fn pointer(payload: Payload, blob_id: &str) -> Result<Pointer, BlobError> {
    let description: FileDraft =
        serde_json::from_str(&payload.preview).map_err(|_| BlobError::Tampered)?;
    if description.size != payload.sealed.plain_len || crate::link::address_host(blob_id).is_none()
    {
        return Err(BlobError::Tampered);
    }
    let document = match payload.document.as_deref() {
        Some(raw) => serde_json::from_str(raw).map_err(|_| BlobError::Tampered)?,
        None => serde_json::Value::Null,
    };
    // The canonical reader keeps the document meta as any receiver reads it.
    let attachment: Attachment = serde_json::from_value(json!({
        "blob_id": blob_id,
        "key": b64url(&payload.sealed.key),
        "digest": b64url(&payload.sealed.digest),
        "size": description.size,
        "media_type": description.media_type,
        "name": description.name,
        "document": document,
    }))
    .map_err(|_| BlobError::Tampered)?;
    Ok(Pointer {
        media: Media {
            attachments: vec![attachment],
            caption: description.caption,
            reply_to: payload.reply_to,
            forwarded: false,
            mentions: Vec::new(),
        },
        text_format: payload.text_format,
    })
}
