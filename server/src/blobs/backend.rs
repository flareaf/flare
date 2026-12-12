//! Where a blob's bytes are kept (docs/guidelines/delivery.md D11, D13;
//! ARCHITECTURE.md §7): the backend is given the bytes under the id and
//! nothing else, and deletes them when the sweeper says so. `FsBackend`
//! keeps each blob as a file of a directory.

use std::io::{self, SeekFrom};
use std::path::{Path, PathBuf};
use std::pin::Pin;

use async_trait::async_trait;
use axum::body::Bytes;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_stream::Stream;
use tokio_util::io::ReaderStream;

use crate::address::BlobId;

/// How much of a file one chunk of a read holds.
const CHUNK: usize = 64 * 1024;

/// A blob's bytes as they arrive, or why they stopped.
pub type ByteStream = Pin<Box<dyn Stream<Item = io::Result<Bytes>> + Send>>;

#[async_trait]
pub trait BlobBackend: Send + Sync {
    /// Stores the whole of `file` as the blob `id`.
    async fn put_file(&self, id: &BlobId, file: &Path) -> Result<(), BlobError>;
    /// `len` bytes of the blob from `start`.
    async fn get_range(&self, id: &BlobId, start: u64, len: u64) -> Result<ByteStream, BlobError>;
    /// Deletes the blob. Deleting a blob that is not there is `Ok`.
    async fn delete(&self, id: &BlobId) -> Result<(), BlobError>;
}

/// Why the backend failed.
#[derive(Debug)]
pub enum BlobError {
    /// It holds no blob of that id.
    NotFound,
    Io(io::Error),
    /// The provider answered this status.
    Provider(u16),
}

/// Blobs as files of one directory, each named by its id's local part.
pub struct FsBackend {
    dir: PathBuf,
}

impl FsBackend {
    pub fn new(dir: PathBuf) -> FsBackend {
        FsBackend { dir }
    }

    /// The id parsed, so its local part is 26 base32 characters and names
    /// nothing outside the directory.
    fn path(&self, id: &BlobId) -> PathBuf {
        self.dir.join(id.address().local())
    }

    /// What a file that is not there means: no such blob while the
    /// directory is there, and a blob store that is gone otherwise.
    fn missing(&self, error: io::Error) -> BlobError {
        if error.kind() == io::ErrorKind::NotFound && self.dir.is_dir() {
            BlobError::NotFound
        } else {
            BlobError::Io(error)
        }
    }
}

#[async_trait]
impl BlobBackend for FsBackend {
    /// Copied to a `.part` name, synced, renamed, and the directory synced:
    /// a blob is whole or absent, also after a power loss. A copy that fails
    /// leaves no `.part` behind.
    async fn put_file(&self, id: &BlobId, file: &Path) -> Result<(), BlobError> {
        let path = self.path(id);
        let part = path.with_extension("part");
        let stored = async {
            tokio::fs::copy(file, &part).await?;
            tokio::fs::File::open(&part).await?.sync_all().await?;
            tokio::fs::rename(&part, &path).await?;
            tokio::fs::File::open(&self.dir).await?.sync_all().await
        };
        if let Err(error) = stored.await {
            let _ = tokio::fs::remove_file(&part).await;
            return Err(BlobError::Io(error));
        }
        Ok(())
    }

    async fn get_range(&self, id: &BlobId, start: u64, len: u64) -> Result<ByteStream, BlobError> {
        let opened = tokio::fs::File::open(self.path(id)).await;
        let mut file = opened.map_err(|error| self.missing(error))?;
        file.seek(SeekFrom::Start(start))
            .await
            .map_err(BlobError::Io)?;
        let chunks = ReaderStream::with_capacity(file.take(len), CHUNK);
        Ok(Box::pin(chunks))
    }

    /// Deletes the blob and any `.part` of it a failed copy or a crash
    /// left.
    async fn delete(&self, id: &BlobId) -> Result<(), BlobError> {
        let path = self.path(id);
        for name in [path.with_extension("part"), path] {
            if let Err(error) = tokio::fs::remove_file(name).await {
                match self.missing(error) {
                    BlobError::NotFound => {}
                    other => return Err(other),
                }
            }
        }
        Ok(())
    }
}
