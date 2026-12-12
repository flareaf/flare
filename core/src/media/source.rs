//! Read cached ciphertext for playback or an explicit Save (frontend roadmap
//! decision 34; docs/guidelines/envelopes.md E2–E3, delivery.md D11–D13).

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

use zeroize::Zeroizing;

use crate::blob::BlobError;
use crate::blob::crypto::Opener;
use crate::blob::padme::{CHUNK, LENGTH, SEALED_CHUNK, STREAM_NONCE, chunks, sealed_len};

/// Native snapshot of one authorized attachment. Only the row lookup constructs it.
pub struct MediaSource {
    pub name: Option<String>,
    pub media_type: String,
    pub plain_len: u64,
    pub sealed_len: u64,
    path: PathBuf,
    key: Zeroizing<[u8; 32]>,
    stamp: String,
}

pub(crate) struct MediaSourceFields {
    pub(crate) name: Option<String>,
    pub(crate) media_type: String,
    pub(crate) plain_len: u64,
    pub(crate) sealed_len: u64,
    pub(crate) path: PathBuf,
    pub(crate) key: Zeroizing<[u8; 32]>,
    pub(crate) stamp: String,
}

impl MediaSource {
    pub const MAX_RANGE: u64 = 8 * 1024 * 1024;

    pub(crate) fn new(fields: MediaSourceFields) -> Self {
        Self {
            name: fields.name,
            media_type: fields.media_type,
            plain_len: fields.plain_len,
            sealed_len: fields.sealed_len,
            path: fields.path,
            key: fields.key,
            stamp: fields.stamp,
        }
    }

    /// Native-only identity for rechecking the row before releasing plaintext.
    pub fn stamp(&self) -> &str {
        &self.stamp
    }

    /// Read the inclusive plaintext range, with no result if any sampled chunk fails.
    pub fn read_range(&self, start: u64, end: u64) -> Result<Vec<u8>, BlobError> {
        if start > end || end >= self.plain_len || end - start >= Self::MAX_RANGE {
            return Err(BlobError::Tampered);
        }
        let first = payload_chunk(start)?;
        let last = payload_chunk(end)?;
        let mut stream = CachedStream::open(self)?;
        let mut out = Zeroizing::new(Vec::new());
        let append = |out: &mut Vec<u8>, index: u64, data: &[u8]| {
            let offset = (index * CHUNK as u64).saturating_sub(LENGTH as u64);
            let from = start.saturating_sub(offset) as usize;
            let to = (end - offset + 1).min(data.len() as u64) as usize;
            out.extend_from_slice(&data[from..to]);
        };

        // Even a suffix needs the authenticated length from the first chunk.
        stream.read_chunk(0, |data| {
            out.reserve_exact((end - start + 1) as usize);
            if first == 0 {
                append(&mut out, 0, data);
            }
            Ok(())
        })?;
        if first > 1 {
            stream.seek_chunk(first)?;
        }
        for index in first.max(1)..=last {
            stream.read_chunk(index, |data| {
                append(&mut out, index, data);
                Ok(())
            })?;
        }
        Ok(std::mem::take(&mut *out))
    }

    /// Stream authenticated chunks to an explicit sink. On error the caller must
    /// discard the sink, which may already contain an authenticated prefix.
    pub fn copy_plain(&self, out: &mut impl Write) -> Result<(), BlobError> {
        let mut stream = CachedStream::open(self)?;
        for index in 0..stream.count {
            stream.read_chunk(index, |data| Ok(out.write_all(data)?))?;
        }
        Ok(())
    }
}

fn payload_chunk(offset: u64) -> Result<u64, BlobError> {
    let payload_offset = offset
        .checked_add(LENGTH as u64)
        .ok_or(BlobError::Tampered)?;
    Ok(payload_offset / CHUNK as u64)
}

struct CachedStream {
    file: File,
    opener: Opener,
    plain_len: u64,
    count: u64,
    final_size: usize,
    sealed: Vec<u8>,
}

impl CachedStream {
    fn open(source: &MediaSource) -> Result<Self, BlobError> {
        let total = source.sealed_len;
        if total == 0 || total != sealed_len(source.plain_len) {
            return Err(BlobError::Tampered);
        }
        let mut file = File::open(&source.path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() != total {
            return Err(BlobError::Tampered);
        }
        let mut nonce = [0; STREAM_NONCE];
        file.read_exact(&mut nonce)?;
        let count = chunks(total);
        let final_size = (total - STREAM_NONCE as u64 - (count - 1) * SEALED_CHUNK as u64) as usize;
        let buffer_size = if count == 1 { final_size } else { SEALED_CHUNK };
        Ok(Self {
            file,
            opener: Opener::new(&source.key, nonce),
            plain_len: source.plain_len,
            count,
            final_size,
            sealed: vec![0; buffer_size],
        })
    }

    fn seek_chunk(&mut self, index: u64) -> Result<(), BlobError> {
        let offset = index
            .checked_mul(SEALED_CHUNK as u64)
            .and_then(|offset| offset.checked_add(STREAM_NONCE as u64))
            .ok_or(BlobError::Tampered)?;
        self.file.seek(SeekFrom::Start(offset))?;
        Ok(())
    }

    fn read_chunk(
        &mut self,
        index: u64,
        emit: impl FnOnce(&[u8]) -> Result<(), BlobError>,
    ) -> Result<(), BlobError> {
        let last = index + 1 == self.count;
        let size = if last { self.final_size } else { SEALED_CHUNK };
        let sealed = &mut self.sealed[..size];
        self.file.read_exact(sealed)?;
        let plain = Zeroizing::new(self.opener.open_chunk(index, sealed, last)?);
        let start = if index == 0 {
            if !plain.starts_with(&self.plain_len.to_be_bytes()) {
                return Err(BlobError::Tampered);
            }
            LENGTH
        } else {
            0
        };
        // The canonical sealed length bounds chunk positions and ensures the
        // authenticated payload has room for the length prefix and file bytes.
        let payload_len = self.plain_len + LENGTH as u64;
        let available = payload_len.saturating_sub(index * CHUNK as u64);
        let end = available.min(plain.len() as u64) as usize;
        if plain[end..].iter().any(|&byte| byte != 0) {
            return Err(BlobError::Tampered);
        }
        emit(&plain[start..end])
    }
}

#[cfg(test)]
mod tests;
