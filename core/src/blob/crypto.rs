//! Authenticated blob chunks: contracts/blob_stream.json, docs/guidelines/envelopes.md E1,
//! and frontend roadmap decision 34 (downloaded media remains ciphertext).

mod files;
pub(crate) use files::open_into;

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

use chacha20poly1305::aead::{AeadInPlace, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use hkdf::Hkdf;
use sha2::{Digest, Sha256};
use zeroize::{Zeroize, Zeroizing};

use super::BlobError;
use super::padme::{CHUNK, LENGTH, SEALED_CHUNK, STREAM_NONCE, TAG, chunks, sealed_len};
use crate::codec::{random, sha256};
use files::with_new_file;

const MIN_STREAM: usize = STREAM_NONCE + TAG + LENGTH;

/// Ciphertext metadata; the file key must stay on the native side.
pub struct Sealed {
    pub key: [u8; 32],
    pub digest: [u8; 32],
    pub plain_len: u64,
    pub sealed_len: u64,
}

impl Drop for Sealed {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

impl std::fmt::Debug for Sealed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sealed")
            .field("digest", &self.digest)
            .field("plain_len", &self.plain_len)
            .field("sealed_len", &self.sealed_len)
            .finish_non_exhaustive()
    }
}

fn cipher(key: &[u8; 32], nonce: &[u8; STREAM_NONCE]) -> ChaCha20Poly1305 {
    let mut derived = Zeroizing::new([0; 32]);
    // 32 bytes is below HKDF-SHA256's 8160-byte expansion limit.
    let _ = Hkdf::<Sha256>::new(Some(nonce), key).expand(b"flare blob v1", &mut *derived);
    ChaCha20Poly1305::new((&*derived).into())
}

fn chunk_nonce(index: u64, last: bool) -> Nonce {
    let mut nonce = [0; 12];
    nonce[3..11].copy_from_slice(&index.to_be_bytes());
    nonce[11] = u8::from(last);
    nonce.into()
}

pub struct Sealer {
    aead: ChaCha20Poly1305,
    nonce: Option<[u8; STREAM_NONCE]>,
    pending: Zeroizing<Vec<u8>>,
    remaining: u64,
    payload_len: u64,
    chunk_count: u64,
    index: u64,
    failed: bool,
}

impl Sealer {
    /// The caller must never reuse a `(key, nonce)` pair. Prefer `seal_with`
    /// or `seal_file` when there is no need to manage the stream nonce.
    pub fn new(key: &[u8; 32], nonce: [u8; STREAM_NONCE], plain_len: u64) -> Self {
        let total = sealed_len(plain_len);
        let chunk_count = if total == 0 { 0 } else { chunks(total) };
        let payload_len = total.saturating_sub(STREAM_NONCE as u64 + chunk_count * TAG as u64);
        let mut pending =
            Zeroizing::new(Vec::with_capacity(payload_len.min(CHUNK as u64) as usize));
        pending.extend_from_slice(&plain_len.to_be_bytes());
        Self {
            aead: cipher(key, &nonce),
            nonce: Some(nonce),
            pending,
            remaining: plain_len,
            payload_len,
            chunk_count,
            index: 0,
            failed: total == 0,
        }
    }

    /// Emit the header and completed nonfinal chunks; `finish` seals the final chunk.
    pub fn push(&mut self, plain: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let result = self.push_to(plain, |bytes| {
            out.extend_from_slice(bytes);
            Ok(())
        });
        if result.is_err() {
            self.failed = true;
            out.clear();
        }
        out
    }

    fn push_to(
        &mut self,
        mut plain: &[u8],
        mut write: impl FnMut(&[u8]) -> Result<(), BlobError>,
    ) -> Result<(), BlobError> {
        if self.failed || plain.len() as u64 > self.remaining {
            return Err(BlobError::Tampered);
        }
        if let Some(nonce) = self.nonce.take() {
            write(&nonce)?;
        }
        self.remaining -= plain.len() as u64;
        while !plain.is_empty() {
            let take = plain.len().min(CHUNK - self.pending.len());
            let (piece, rest) = plain.split_at(take);
            self.pending.extend_from_slice(piece);
            plain = rest;
            if self.pending.len() == CHUNK && self.index + 1 < self.chunk_count {
                self.emit_chunk(&mut write)?;
            }
        }
        Ok(())
    }

    pub fn finish(self) -> Result<Vec<u8>, BlobError> {
        let mut out = Vec::new();
        self.finish_to(|bytes| {
            out.extend_from_slice(bytes);
            Ok(())
        })?;
        Ok(out)
    }

    fn finish_to(
        mut self,
        mut write: impl FnMut(&[u8]) -> Result<(), BlobError>,
    ) -> Result<(), BlobError> {
        if self.failed || self.remaining != 0 {
            return Err(BlobError::Tampered);
        }
        if let Some(nonce) = self.nonce.take() {
            write(&nonce)?;
        }
        while self.index < self.chunk_count {
            let size = (self.payload_len - self.index * CHUNK as u64).min(CHUNK as u64);
            self.pending.resize(size as usize, 0);
            self.emit_chunk(&mut write)?;
        }
        Ok(())
    }

    fn emit_chunk(
        &mut self,
        mut write: impl FnMut(&[u8]) -> Result<(), BlobError>,
    ) -> Result<(), BlobError> {
        let nonce = chunk_nonce(self.index, self.index + 1 == self.chunk_count);
        let tag = self
            .aead
            .encrypt_in_place_detached(&nonce, b"", &mut self.pending)
            .map_err(|_| BlobError::Tampered)?;
        write(&self.pending)?;
        write(&tag)?;
        self.pending.clear();
        self.index += 1;
        Ok(())
    }
}

pub struct Opener {
    aead: ChaCha20Poly1305,
}

impl Opener {
    pub fn new(key: &[u8; 32], nonce: [u8; STREAM_NONCE]) -> Self {
        Self {
            aead: cipher(key, &nonce),
        }
    }

    pub fn open_chunk(&self, index: u64, sealed: &[u8], last: bool) -> Result<Vec<u8>, BlobError> {
        let size = chunk_payload_len(sealed.len(), last)?;
        let (ciphertext, tag) = sealed.split_at(size);
        let mut plain = ciphertext.to_vec();
        self.decrypt(index, last, &mut plain, tag)?;
        Ok(plain)
    }

    pub(crate) fn decrypt(
        &self,
        index: u64,
        last: bool,
        bytes: &mut [u8],
        tag: &[u8],
    ) -> Result<(), BlobError> {
        let tag: &[u8; TAG] = tag.try_into().map_err(|_| BlobError::Tampered)?;
        self.aead
            .decrypt_in_place_detached(&chunk_nonce(index, last), b"", bytes, tag.into())
            .map_err(|_| BlobError::Tampered)
    }
}

fn chunk_payload_len(size: usize, last: bool) -> Result<usize, BlobError> {
    if size <= TAG || size > SEALED_CHUNK || (!last && size != SEALED_CHUNK) {
        return Err(BlobError::Tampered);
    }
    Ok(size - TAG)
}

pub fn seal_with(key: &[u8; 32], plain: &[u8]) -> Result<(Sealed, Vec<u8>), BlobError> {
    let plain_len = plain.len() as u64;
    let mut sealer = Sealer::new(key, random(), plain_len);
    let mut bytes = sealer.push(plain);
    sealer.finish_to(|chunk| {
        bytes.extend_from_slice(chunk);
        Ok(())
    })?;
    Ok((metadata(*key, sha256(&bytes), plain_len), bytes))
}

pub fn seal_bytes(plain: &[u8]) -> Result<(Sealed, Vec<u8>), BlobError> {
    seal_with(&Zeroizing::new(random()), plain)
}

pub fn seal_file(src: &Path, dest: &Path) -> Result<Sealed, BlobError> {
    let src = File::open(src).map_err(|_| BlobError::Io)?;
    let plain_len = src.metadata().map_err(|_| BlobError::Io)?.len();
    seal_reader_to_file(src, plain_len, dest)
}

pub(crate) fn seal_reader_to_file(
    mut src: impl Read,
    plain_len: u64,
    dest: &Path,
) -> Result<Sealed, BlobError> {
    let key = Zeroizing::new(random());
    let mut sealer = Sealer::new(&key, random(), plain_len);
    if sealer.failed {
        return Err(BlobError::Tampered);
    }
    let digest = with_new_file(dest, |dest| {
        let mut digest = Sha256::new();
        let mut buffer = Zeroizing::new(vec![0; CHUNK]);
        let mut remaining = plain_len;
        while remaining != 0 {
            let size = remaining.min(CHUNK as u64) as usize;
            read_exact(&mut src, &mut buffer[..size])?;
            remaining -= size as u64;
            sealer.push_to(&buffer[..size], |bytes| {
                write_hashed(dest, &mut digest, bytes)
            })?;
        }
        require_eof(&mut src)?;
        sealer.finish_to(|bytes| write_hashed(dest, &mut digest, bytes))?;
        Ok(digest.finalize().into())
    })?;
    Ok(metadata(*key, digest, plain_len))
}

fn metadata(key: [u8; 32], digest: [u8; 32], plain_len: u64) -> Sealed {
    Sealed {
        key,
        digest,
        plain_len,
        sealed_len: sealed_len(plain_len),
    }
}

fn write_hashed(dest: &mut File, digest: &mut Sha256, bytes: &[u8]) -> Result<(), BlobError> {
    dest.write_all(bytes).map_err(|_| BlobError::Io)?;
    digest.update(bytes);
    Ok(())
}

/// Open to a new, caller-supplied plaintext sink. Never use this for caching media.
pub fn open_file(src: &Path, dest: &Path, key: &[u8; 32]) -> Result<u64, BlobError> {
    let src = File::open(src)?;
    let total = src.metadata()?.len();
    with_new_file(dest, |dest| {
        visit_plain(src, total, key, |_, chunk| {
            dest.write_all(chunk).map_err(|_| BlobError::Io)
        })
    })
}

pub fn open_bytes(sealed: &[u8], key: &[u8; 32]) -> Result<Vec<u8>, BlobError> {
    let mut plain = Zeroizing::new(Vec::new());
    visit_plain(sealed, sealed.len() as u64, key, |_, chunk| {
        plain.extend_from_slice(chunk);
        Ok(())
    })?;
    Ok(std::mem::take(&mut *plain))
}

fn visit_plain(
    mut src: impl Read,
    total: u64,
    key: &[u8; 32],
    mut visit: impl FnMut(u64, &[u8]) -> Result<(), BlobError>,
) -> Result<u64, BlobError> {
    if total < MIN_STREAM as u64 {
        return Err(BlobError::Tampered);
    }
    let count = chunks(total);
    let final_size = total - STREAM_NONCE as u64 - (count - 1) * SEALED_CHUNK as u64;
    chunk_payload_len(final_size as usize, true)?;
    let payload_len = total - STREAM_NONCE as u64 - count * TAG as u64;
    let mut nonce = [0; STREAM_NONCE];
    read_exact(&mut src, &mut nonce)?;
    let opener = Opener::new(key, nonce);
    let size = if count == 1 {
        final_size as usize
    } else {
        SEALED_CHUNK
    };
    let mut buffer = Zeroizing::new(vec![0; size]);
    let mut plain_len = 0;
    let mut remaining = 0;
    for index in 0..count {
        let last = index + 1 == count;
        let size = if last {
            final_size as usize
        } else {
            SEALED_CHUNK
        };
        let sealed = &mut buffer[..size];
        read_exact(&mut src, sealed)?;
        let (plain, tag) = sealed.split_at_mut(size - TAG);
        opener.decrypt(index, last, plain, tag)?;
        let data = if index == 0 {
            let (length, data) = plain.split_at(LENGTH);
            plain_len = u64::from_be_bytes(length.try_into().map_err(|_| BlobError::Tampered)?);
            if plain_len > payload_len - LENGTH as u64 {
                return Err(BlobError::Tampered);
            }
            remaining = plain_len;
            data
        } else {
            plain
        };
        let take = remaining.min(data.len() as u64) as usize;
        let (file, padding) = data.split_at(take);
        if padding.iter().any(|&byte| byte != 0) {
            return Err(BlobError::Tampered);
        }
        if index == 0 || !file.is_empty() {
            visit(plain_len, file)?;
        }
        remaining -= take as u64;
    }
    require_eof(&mut src)?;
    Ok(plain_len)
}

fn read_exact(src: &mut impl Read, buffer: &mut [u8]) -> Result<(), BlobError> {
    src.read_exact(buffer).map_err(|error| match error.kind() {
        io::ErrorKind::UnexpectedEof => BlobError::Tampered,
        _ => BlobError::Io,
    })
}

fn require_eof(src: &mut impl Read) -> Result<(), BlobError> {
    // A one-byte `read_exact` retries interruptions without swallowing other I/O errors.
    match src.read_exact(&mut [0]) {
        Ok(()) => Err(BlobError::Tampered),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(()),
        Err(_) => Err(BlobError::Io),
    }
}

#[cfg(test)]
mod tests;
