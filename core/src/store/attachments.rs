//! Attachment sidecars and presentation metadata in SQLCipher
//! (docs/guidelines/envelopes.md E2, E10; docs/guidelines/delivery.md D13;
//! docs/guidelines/text.md T2, T6).

use rusqlite::{Connection, Row, params};

use super::{StoreError, sql_uint};
use crate::agents::host::{HostFile, HostKind};
use crate::blob::BlobRef;
use crate::outcome::{AttachmentState, AttachmentView};

pub(crate) mod demand;
pub(crate) mod incoming;
pub(crate) mod outgoing;
pub(crate) mod progressive;

pub(crate) const MIGRATION: &str = "
    CREATE TABLE attachments (chat_id TEXT NOT NULL, message_id TEXT NOT NULL, idx INTEGER NOT NULL,
        media_type TEXT NOT NULL, name TEXT, size INTEGER NOT NULL CHECK (size >= 0), width INTEGER, height INTEGER,
        duration_ms INTEGER, waveform TEXT, thumbnail TEXT, blob_id TEXT, key BLOB NOT NULL, digest BLOB NOT NULL,
        sealed_len INTEGER NOT NULL, transfer_id TEXT, state TEXT NOT NULL, local_path TEXT, at INTEGER NOT NULL,
        PRIMARY KEY (chat_id, message_id, idx),
        FOREIGN KEY (chat_id, message_id) REFERENCES messages (chat_id, id) ON DELETE CASCADE);
    CREATE INDEX attachments_by_chat ON attachments (chat_id, at);
";

/// An image's optional description (T2), only ever inside SQLCipher.
pub(crate) const ALT_MIGRATION: &str = "ALTER TABLE attachments ADD COLUMN alt TEXT;";

/// A long form's state on its one attachment (E10): NULL for any other
/// file, 1 claimed by its sender, 2 verified against the cached source, 0
/// differs. `mentions` holds the resolved members an outgoing long form
/// names until its pointer is queued.
pub(crate) const DOCUMENT_MIGRATION: &str = "
    ALTER TABLE attachments ADD COLUMN long_form INTEGER CHECK (long_form IN (0, 1, 2));
    ALTER TABLE attachments ADD COLUMN mentions TEXT;";

/// A PDF's page count and its first page as a small JPEG (E10), from its
/// pointer or its sender's own core; NULL for every other file.
pub(crate) const PDF_MIGRATION: &str = "
    ALTER TABLE attachments ADD COLUMN page_count INTEGER CHECK (page_count BETWEEN 1 AND 2000);
    ALTER TABLE attachments ADD COLUMN cover TEXT;";

/// A video's checked progressive commitments (E12), native only and never
/// in a view; and the signed final-byte read a progressive download still
/// owes its relay once its whole copy is durable (D13). Both are written
/// only by the progressive-video build; a marker goes with its row.
pub(crate) const PROGRESSIVE_MIGRATION: &str = "
    ALTER TABLE attachments ADD COLUMN progressive BLOB;
    CREATE TABLE progressive_reads (
        chat_id TEXT NOT NULL, message_id TEXT NOT NULL, idx INTEGER NOT NULL,
        digest BLOB NOT NULL, due_at INTEGER NOT NULL DEFAULT 0,
        attempts INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
        PRIMARY KEY (chat_id, message_id, idx),
        FOREIGN KEY (chat_id, message_id, idx)
            REFERENCES attachments (chat_id, message_id, idx) ON DELETE CASCADE
    ) STRICT, WITHOUT ROWID;";

pub(crate) struct Incoming {
    pub blob: BlobRef,
    pub media_type: String,
    pub name: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration_ms: Option<u32>,
    pub waveform: Option<String>,
    pub thumbnail: Option<String>,
    pub alt: Option<String>,
    pub sealed_len: u64,
    pub gone: bool,
    /// The sender claims a long form (E10); verified once cached.
    pub long_form: bool,
    /// A PDF's page count and cover, checked (E10).
    pub pages: Option<u32>,
    pub cover: Option<String>,
    /// A video's checked commitments (E12); native only.
    pub progressive: Option<Vec<u8>>,
}

pub(crate) fn insert(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
    at: u64,
    files: &[Incoming],
) -> Result<(), StoreError> {
    let mut statement = conn.prepare_cached(
        "INSERT INTO attachments
            (chat_id, message_id, idx, media_type, name, size, width, height, duration_ms,
             waveform, thumbnail, blob_id, key, digest, sealed_len, state, at, alt, long_form,
             page_count, cover, progressive)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18,
                 ?19, ?20, ?21, ?22)",
    )?;
    let at = sql_uint(at)?;
    for (index, file) in files.iter().enumerate() {
        statement.execute(params![
            chat_id,
            message_id,
            u32::try_from(index).map_err(|_| StoreError::Db)?,
            file.media_type,
            file.name,
            sql_uint(file.blob.plain_len)?,
            file.width,
            file.height,
            file.duration_ms,
            file.waveform,
            file.thumbnail,
            file.blob.blob_id,
            file.blob.key,
            file.blob.digest.as_ref().ok_or(StoreError::Db)?,
            sql_uint(file.sealed_len)?,
            if file.gone { "gone" } else { "remote" },
            at,
            file.alt,
            file.long_form.then_some(1),
            file.pages,
            file.cover,
            file.progressive,
        ])?;
    }
    crate::media::prefs::wants(conn, chat_id, message_id)
}

/// What a host reads of a file, for [`file`]: its facts, its image
/// description, its long-form claim and a PDF's page count (E10).
macro_rules! host_cols {
    () => {
        "a.idx, a.name, a.media_type, a.size, a.width, a.height, a.duration_ms, a.alt,
         a.long_form, a.page_count"
    };
}
pub(crate) use host_cols;

pub(crate) fn files(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
) -> Result<Vec<HostFile>, StoreError> {
    let mut statement = conn.prepare_cached(concat!(
        "SELECT ",
        host_cols!(),
        " FROM attachments a WHERE a.chat_id = ?1 AND a.message_id = ?2 ORDER BY a.idx",
    ))?;
    let rows = statement.query_map(params![chat_id, message_id], file)?;
    rows.collect::<Result<_, _>>().map_err(Into::into)
}

pub(crate) fn has_any(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
) -> Result<bool, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM attachments WHERE (chat_id, message_id) = (?1, ?2))",
    )?;
    Ok(statement.query_row(params![chat_id, message_id], |row| row.get(0))?)
}

/// Whether this message is a verified long form (E10): its one file holds
/// the source its caption opens.
pub(crate) fn long_form_verified(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
) -> Result<bool, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT count(*) = 1 AND coalesce(max(long_form), 0) = 2 FROM attachments
         WHERE (chat_id, message_id) = (?1, ?2)",
    )?;
    Ok(statement.query_row(params![chat_id, message_id], |row| row.get(0))?)
}

// `manual_download`: a received file no transfer is scheduled for, whether
// the policy left it or the person cleared its copy; only a tap fetches it.
// A Play's demand schedules one as much as a want does.
macro_rules! view_cols {
    () => {
        "a.idx, a.media_type, a.name, a.size, a.width, a.height, a.duration_ms,
         a.waveform, a.thumbnail, a.transfer_id,
         CASE WHEN a.state = 'downloading' AND a.wanted = 0 AND a.play_demand = 0
              THEN 'remote' ELSE a.state END,
         a.wanted = 0 AND a.play_demand = 0 AND a.state IN ('remote', 'downloading'),
         a.alt, a.long_form"
    };
}
pub(crate) use view_cols;

/// What [`view`] reads after [`view_cols`]: a PDF's page count and cover.
macro_rules! document_cols {
    () => {
        "a.page_count, a.cover"
    };
}
pub(crate) use document_cols;

pub(crate) fn views(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
) -> Result<Vec<AttachmentView>, StoreError> {
    let mut statement = conn.prepare_cached(concat!(
        "SELECT ",
        view_cols!(),
        ", ",
        document_cols!(),
        " FROM attachments a WHERE a.chat_id = ?1 AND a.message_id = ?2 ORDER BY a.idx",
    ))?;
    let rows = statement.query_map(params![chat_id, message_id], |row| view(row, 0))?;
    rows.collect::<Result<_, _>>().map_err(Into::into)
}

pub(crate) fn view(row: &Row<'_>, offset: usize) -> rusqlite::Result<AttachmentView> {
    let media_type: String = row.get(offset + 1)?;
    let document = crate::document::view(
        &media_type,
        row.get(offset + 13)?,
        row.get(offset + 14)?,
        row.get(offset + 15)?,
    );
    Ok(AttachmentView {
        index: row.get(offset)?,
        media_type,
        name: row.get(offset + 2)?,
        size: super::read_uint(row, offset + 3)?,
        width: row.get(offset + 4)?,
        height: row.get(offset + 5)?,
        duration_ms: row.get(offset + 6)?,
        waveform: row.get(offset + 7)?,
        thumbnail: row.get(offset + 8)?,
        transfer_id: row.get(offset + 9)?,
        state: state(row.get_ref(offset + 10)?)?,
        manual_download: row.get(offset + 11)?,
        alt: row.get(offset + 12)?,
        document,
    })
}

pub(crate) fn for_message(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
    index: u32,
) -> Result<Option<(HostFile, BlobRef)>, StoreError> {
    incoming::host_file(conn, chat_id, message_id, index)
}

fn state(value: rusqlite::types::ValueRef<'_>) -> rusqlite::Result<AttachmentState> {
    use rusqlite::types::ValueRef::Text;
    match value {
        Text(b"uploading") => Ok(AttachmentState::Uploading),
        Text(b"failed") => Ok(AttachmentState::Failed),
        Text(b"sent") => Ok(AttachmentState::Sent),
        Text(b"remote") => Ok(AttachmentState::Remote),
        Text(b"downloading") => Ok(AttachmentState::Downloading),
        Text(b"cached") => Ok(AttachmentState::Cached),
        Text(b"gone") => Ok(AttachmentState::Gone),
        _ => Err(rusqlite::Error::InvalidQuery),
    }
}

fn state_name(state: AttachmentState) -> &'static str {
    match state {
        AttachmentState::Uploading => "uploading",
        AttachmentState::Failed => "failed",
        AttachmentState::Sent => "sent",
        AttachmentState::Remote => "remote",
        AttachmentState::Downloading => "downloading",
        AttachmentState::Cached => "cached",
        AttachmentState::Gone => "gone",
    }
}

/// A row read with [`host_cols`] first: a long form only as its sender
/// claimed it or a cache verified it (1 or 2), never one that differs.
pub(crate) fn file(row: &Row<'_>) -> rusqlite::Result<HostFile> {
    let media_type: String = row.get(2)?;
    let long_form = matches!(row.get::<_, Option<u8>>(8)?, Some(1 | 2));
    Ok(HostFile {
        index: row.get(0)?,
        name: row
            .get::<_, Option<String>>(1)?
            .unwrap_or_else(|| "File".into()),
        kind: HostKind::of(&media_type, long_form),
        media_type,
        size: row.get::<_, i64>(3)? as u64,
        width: row.get(4)?,
        height: row.get(5)?,
        duration_ms: row.get(6)?,
        description: row.get(7)?,
        pages: row.get(9)?,
    })
}
