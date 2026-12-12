//! A history pointer travels inside the own group, but only the intended
//! MLS device can open its archive key (ARCHITECTURE.md D12; envelopes.md E1–E4).

use ed25519_dalek::SigningKey;
use serde::{Deserialize, Serialize};

use crate::blob::BlobRef;
use crate::codec::{b64url, unb64url};
use crate::link::address_host;
use crate::seal::{OVERHEAD, open_with, seal_to};

const KEY_SEAL: usize = 32 + OVERHEAD;
const ENCODED_KEY: usize = (KEY_SEAL * 4).div_ceil(3);
const DOMAIN: &[u8] = b"flare history key v1\0";

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct HistoryPointer {
    pub device: String,
    pub blob: HistoryBlob,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct HistoryBlob {
    pub blob_id: String,
    pub sealed_key: String,
    pub digest: String,
    pub size: u64,
}

/// A receipt from the target's authenticated own leaf, never the cell.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct HistoryReceipt {
    pub blob_id: String,
    pub expired: bool,
}

impl HistoryPointer {
    pub(crate) fn seal(device: &str, subject: &[u8; 32], blob: &BlobRef) -> Option<Self> {
        let digest = blob.digest?;
        let info = context(device, subject, &blob.blob_id, blob.plain_len, &digest)?;
        let sealed = seal_to(subject, &info, &blob.key)?;
        Some(Self {
            device: device.to_owned(),
            blob: HistoryBlob {
                blob_id: blob.blob_id.clone(),
                sealed_key: b64url(&sealed),
                digest: b64url(&digest),
                size: blob.plain_len,
            },
        })
    }

    pub(super) fn valid_descriptor(&self) -> bool {
        address_host(&self.device).is_some()
            && address_host(&self.blob.blob_id).is_some()
            && super::archive::fits(self.blob.size)
            && self.blob.digest.len() == 43
            && self.blob.sealed_key.len() == ENCODED_KEY
            && unb64url(&self.blob.digest).is_some_and(|digest| digest.len() == 32)
            && unb64url(&self.blob.sealed_key).is_some_and(|seal| seal.len() == KEY_SEAL)
    }

    pub(crate) fn open(&self, device: &str, key: &SigningKey) -> Option<BlobRef> {
        if self.device != device
            || self.blob.sealed_key.len() != ENCODED_KEY
            || self.blob.digest.len() != 43
        {
            return None;
        }
        let digest = unb64url(&self.blob.digest)?.try_into().ok()?;
        let info = context(
            device,
            key.verifying_key().as_bytes(),
            &self.blob.blob_id,
            self.blob.size,
            &digest,
        )?;
        let sealed = unb64url(&self.blob.sealed_key)?;
        let plain = open_with(key, &info, &sealed)?;
        Some(BlobRef {
            blob_id: self.blob.blob_id.clone(),
            key: plain.as_slice().try_into().ok()?,
            digest: Some(digest),
            plain_len: self.blob.size,
        })
    }
}

fn context(
    device: &str,
    subject: &[u8; 32],
    blob_id: &str,
    len: u64,
    digest: &[u8; 32],
) -> Option<Vec<u8>> {
    address_host(device)?;
    address_host(blob_id)?;
    if !super::archive::fits(len) {
        return None;
    }
    let mut bytes = Vec::with_capacity(DOMAIN.len() + device.len() + blob_id.len() + 74);
    bytes.extend_from_slice(DOMAIN);
    bytes.extend_from_slice(device.as_bytes());
    bytes.push(0);
    bytes.extend_from_slice(blob_id.as_bytes());
    bytes.push(0);
    bytes.extend_from_slice(&len.to_be_bytes());
    bytes.extend_from_slice(digest);
    bytes.extend_from_slice(subject);
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_named_leaf_can_open_the_key_for_the_original_archive() -> Result<(), &'static str> {
        let laptop = SigningKey::from_bytes(&[3; 32]);
        let tablet = SigningKey::from_bytes(&[4; 32]);
        let device = "aaaaaaaaaaaaaaaaaaaaaaaaaa@cell.test";
        let other = "aaaaaaaaaaaaaaaaaaaaaaaaae@cell.test";
        let blob = BlobRef {
            blob_id: "aaaaaaaaaaaaaaaaaaaaaaaaai@cell.test".into(),
            key: [9; 32],
            digest: Some([32; 32]),
            plain_len: 42,
        };
        let mut pointer = HistoryPointer::seal(device, laptop.verifying_key().as_bytes(), &blob)
            .ok_or("could not seal the archive key")?;
        assert_eq!(pointer.open(device, &laptop), Some(blob));
        assert!(pointer.open(other, &laptop).is_none());
        assert!(pointer.open(device, &tablet).is_none());
        pointer.blob.size += 1;
        assert!(pointer.open(device, &laptop).is_none());
        Ok(())
    }
}
