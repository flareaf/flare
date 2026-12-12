//! In-memory history shared with a linked device (ARCHITECTURE.md D12;
//! docs/guidelines/envelopes.md E1, E2; docs/guidelines/cells.md C1, C3;
//! docs/guidelines/delivery.md D11; docs/guidelines/text.md T2).

use std::collections::{BTreeMap, HashSet};
use std::io::{self, Write};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};

use crate::blob::padme::sealed_len;
use crate::content::{SyncBlock, SyncContact, SyncSetting};
use crate::link::address_host;
use crate::text::{MAX_TEXT_BYTES, clean_portable_text};

pub(crate) const VERSION: u8 = 1;
/// The cell's default `FLARE_MAX_BLOB_BYTES` is a sealed size, not JSON bytes.
pub(crate) const MAX_SEALED_BYTES: u64 = 100 * 1024 * 1024;

/// Only portable history. The store projects settled chat rows and shared
/// account state into this type, never the own group or its local settings.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Archive {
    pub v: u8,
    pub chats: Vec<ArchivedChat>,
    pub contacts: Vec<SyncContact>,
    pub blocks: Vec<SyncBlock>,
    pub settings: BTreeMap<String, SyncSetting>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ArchivedChat {
    pub group_id: String,
    /// Oldest first, in the exporting device's durable order, not by clock.
    pub messages: Vec<ArchivedMessage>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ArchivedMessage {
    pub id: String,
    pub mine: bool,
    pub text: String,
    pub at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    pub sender: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub forwarded: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mentions_me: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edited_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit_event: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retracted: bool,
}

/// Safe to report without including plaintext from a JSON error or a record.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ArchiveError {
    TooLarge,
    Json,
    Version,
    GroupId,
    DuplicateGroup,
    MessageId,
    MessageText,
    MessageTime,
    MessageSender,
    MessageEdit,
}

pub(crate) fn valid_group_id(id: &str) -> bool {
    address_host(id).is_some()
}

pub(crate) fn valid_message_id(id: &str) -> bool {
    encoded_bytes::<16>(id)
}

fn encoded_bytes<const N: usize>(value: &str) -> bool {
    value.len() == (N * 8).div_ceil(6)
        && matches!(URL_SAFE_NO_PAD.decode_slice(value, &mut [0; N]), Ok(count) if count == N)
}

impl Archive {
    pub(crate) fn encode(&self) -> Result<Vec<u8>, ArchiveError> {
        self.encode_bounded(MAX_SEALED_BYTES)
    }

    /// No archive escapes this function until all of its records are valid.
    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, ArchiveError> {
        Self::decode_bounded(bytes, MAX_SEALED_BYTES)
    }

    fn validate(&self) -> Result<(), ArchiveError> {
        if self.v != VERSION {
            return Err(ArchiveError::Version);
        }
        let mut groups = HashSet::new();
        for chat in &self.chats {
            if !valid_group_id(&chat.group_id) {
                return Err(ArchiveError::GroupId);
            }
            if !groups.insert(chat.group_id.as_str()) {
                return Err(ArchiveError::DuplicateGroup);
            }
            for message in &chat.messages {
                message.validate()?;
            }
        }
        Ok(())
    }

    fn encode_bounded(&self, max_sealed: u64) -> Result<Vec<u8>, ArchiveError> {
        self.validate()?;
        let mut buffer = BoundedJson {
            bytes: Vec::new(),
            limit: max_plain_len(max_sealed) as usize,
        };
        serde_json::to_writer(&mut buffer, self).map_err(|error| {
            if error.io_error_kind() == Some(io::ErrorKind::FileTooLarge) {
                ArchiveError::TooLarge
            } else {
                ArchiveError::Json
            }
        })?;
        Ok(buffer.bytes)
    }

    fn decode_bounded(bytes: &[u8], max_sealed: u64) -> Result<Self, ArchiveError> {
        if !fits_sealed(bytes.len() as u64, max_sealed) {
            return Err(ArchiveError::TooLarge);
        }
        let archive: Self = serde_json::from_slice(bytes).map_err(|_| ArchiveError::Json)?;
        archive.validate()?;
        Ok(archive)
    }
}

impl ArchivedMessage {
    pub(crate) fn is_expired(&self, now: u64) -> bool {
        self.expires_at.is_some_and(|at| at <= now)
    }

    fn validate(&self) -> Result<(), ArchiveError> {
        if !valid_message_id(&self.id)
            || self
                .reply_to
                .as_deref()
                .is_some_and(|id| !valid_message_id(id))
        {
            return Err(ArchiveError::MessageId);
        }
        if self.text.is_empty() != self.retracted
            || self.text.len() > MAX_TEXT_BYTES
            || clean_portable_text(&self.text) != self.text
        {
            return Err(ArchiveError::MessageText);
        }
        // The encrypted timeline stores Unix milliseconds as SQLite INTEGER.
        let max_time = i64::MAX as u64;
        if self.at > max_time || self.expires_at.is_some_and(|at| at > max_time) {
            return Err(ArchiveError::MessageTime);
        }
        match (self.edited_at, self.edit_event.as_deref()) {
            (None, None) => {}
            (Some(at), Some(event))
                if !self.retracted && at <= i64::MAX as u64 && valid_message_id(event) => {}
            _ => return Err(ArchiveError::MessageEdit),
        }
        if self
            .sender
            .as_deref()
            .is_some_and(|sender| !encoded_bytes::<32>(sender))
        {
            return Err(ArchiveError::MessageSender);
        }
        Ok(())
    }
}

pub(super) fn fits(plain: u64) -> bool {
    fits_sealed(plain, MAX_SEALED_BYTES)
}

fn fits_sealed(plain: u64, limit: u64) -> bool {
    (1..=limit).contains(&sealed_len(plain))
}

/// Invert the actual stream sizing once, so each JSON write only needs a
/// byte-count check. The sealed ceiling is a strict upper bound on plaintext.
fn max_plain_len(max_sealed: u64) -> u64 {
    let (mut low, mut high) = (0, max_sealed);
    while high - low > 1 {
        let plain = low + (high - low) / 2;
        if fits_sealed(plain, max_sealed) {
            low = plain;
        } else {
            high = plain;
        }
    }
    low
}

struct BoundedJson {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for BoundedJson {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let end = self.bytes.len().saturating_add(bytes.len());
        if end > self.limit {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let capacity = self.bytes.capacity();
        if end > capacity {
            let next = end.max(capacity.saturating_mul(2)).min(self.limit);
            self.bytes.reserve_exact(next - self.bytes.len());
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests;
