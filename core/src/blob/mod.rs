//! Sealed file transfers (ARCHITECTURE.md §5; docs/guidelines/delivery.md
//! D11–D13; docs/guidelines/envelopes.md E1, E3; docs/guidelines/app.md F4).

pub mod crypto;
pub(crate) mod download;
pub mod padme;
// Verified-prefix video (docs/guidelines/envelopes.md E12): every build
// pays a receipt it owes; only the progressive-video build reads groups.
pub(crate) mod segment_read;
#[cfg(feature = "progressive-video")]
pub mod segments;
pub(crate) mod stall;
pub(crate) mod upload;

use std::fmt;
use std::path::Path;

use zeroize::Zeroize;

use crate::engine::Core;
use crate::net::NetError;
use crate::outcome::Event;
use crate::session::Failure;

/// A message's reference to a sealed file. Some callers authenticate its
/// contents after opening it and do not have a digest of the sealed stream.
#[derive(Clone, PartialEq, Eq)]
pub struct BlobRef {
    pub blob_id: String,
    pub key: [u8; 32],
    pub digest: Option<[u8; 32]>,
    pub plain_len: u64,
}

impl fmt::Debug for BlobRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BlobRef")
            .field("plain_len", &self.plain_len)
            .finish_non_exhaustive()
    }
}

impl Drop for BlobRef {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlobError {
    Unreachable,
    Interrupted,
    Refused {
        status: u16,
        code: Option<String>,
        retry_after: Option<u64>,
    },
    Gone,
    Tampered,
    Io,
    Store,
}

impl From<NetError> for BlobError {
    fn from(error: NetError) -> Self {
        match error {
            NetError::Unreachable => Self::Unreachable,
            NetError::AccessPaused => Self::Interrupted,
            NetError::Refused {
                status: 404 | 410, ..
            } => Self::Gone,
            NetError::Refused {
                status,
                code,
                retry_after,
            } => Self::Refused {
                status,
                code,
                retry_after,
            },
            NetError::Unexpected => Self::Io,
        }
    }
}

impl From<Failure> for BlobError {
    fn from(error: Failure) -> Self {
        match error {
            Failure::Net(error) => error.into(),
            Failure::Store
            | Failure::Mls
            | Failure::Policy
            | Failure::Unverified
            | Failure::State => Self::Store,
        }
    }
}

impl From<std::io::Error> for BlobError {
    fn from(_: std::io::Error) -> Self {
        Self::Io
    }
}

/// A delivery token reserves an upload without naming its sender. A read
/// with the device's signature counts toward relay deletion (D13).
pub(crate) enum Auth {
    Token {
        token: Vec<u8>,
        group_id: String,
    },
    /// A read with the token bound to this exact agent transport.
    Agent {
        group_id: String,
    },
    Device,
}

impl Drop for Auth {
    fn drop(&mut self) {
        if let Self::Token { token, .. } = self {
            token.zeroize();
        }
    }
}

pub(crate) enum Source<'a> {
    File(&'a Path),
    Bytes(&'a [u8]),
}

pub(crate) enum Sink<'a> {
    File(&'a Path),
    /// As `File`, with the beat ticked by every chunk written (D12).
    Watched(&'a Path, &'a stall::Beat),
    /// Return authenticated plaintext in memory; file sinks keep ciphertext.
    Bytes(&'a mut Vec<u8>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Upload {
    Done { transfer_id: String, blob: BlobRef },
    Interrupted { transfer_id: String },
    Gone { transfer_id: String },
    Failed { transfer_id: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Download {
    Done { transfer_id: String },
    Interrupted { transfer_id: String },
    Gone,
    Tampered,
    Failed,
}

const MIB: u64 = 1024 * 1024;

/// An address is one path segment, never a route or query supplied by a peer.
fn route(base: &str, id: &str) -> Result<String, BlobError> {
    if id.is_empty()
        || matches!(id, "." | "..")
        || !id.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'@' | b'-' | b'.' | b':' | b'[' | b']')
        })
    {
        return Err(BlobError::Gone);
    }
    Ok(format!("{base}/{id}"))
}

impl Core {
    fn progress(&self, transfer_id: &str, done: u64, total: u64) {
        self.emit(Event::Progress {
            transfer_id: transfer_id.to_owned(),
            done,
            total,
        });
    }
}
