//! What intake learns from the ciphertext it writes: the whole stream's
//! digest, and in a build that plays verified prefixes an MP4's group
//! commitments over the same bytes (docs/guidelines/envelopes.md E2, E12;
//! contracts/blob_stream.json).

use std::fs::File;
use std::io::Write;

use sha2::{Digest, Sha256};

use super::IntakeError;
use crate::blob::crypto::Sealed;

pub(super) struct Hasher {
    whole: Sha256,
    #[cfg(feature = "progressive-video")]
    groups: Option<crate::blob::segments::Committer>,
}

impl Hasher {
    /// `sealed_len` is the exact stream this intake writes.
    pub(super) fn new(media_type: &str, sealed_len: u64) -> Self {
        #[cfg(not(feature = "progressive-video"))]
        let _ = (media_type, sealed_len);
        Self {
            whole: Sha256::new(),
            #[cfg(feature = "progressive-video")]
            groups: media_type
                .eq_ignore_ascii_case(super::super::progressive::MP4)
                .then(|| crate::blob::segments::Committer::new(sealed_len))
                .flatten(),
        }
    }

    /// Write ciphertext to the staged file, then hash exactly what was written.
    pub(super) fn write(&mut self, file: &mut File, bytes: &[u8]) -> Result<(), IntakeError> {
        file.write_all(bytes).map_err(|_| IntakeError::Failed)?;
        self.whole.update(bytes);
        #[cfg(feature = "progressive-video")]
        if let Some(groups) = &mut self.groups {
            groups.update(bytes);
        }
        Ok(())
    }

    /// The stream's metadata, and commitments only over exactly the bytes
    /// it hashed.
    pub(super) fn seal(
        self,
        key: [u8; 32],
        plain_len: u64,
        sealed_len: u64,
    ) -> (Sealed, Option<Box<[u8]>>) {
        let sealed = Sealed {
            key,
            digest: self.whole.finalize().into(),
            plain_len,
            sealed_len,
        };
        #[cfg(feature = "progressive-video")]
        let groups = self
            .groups
            .and_then(crate::blob::segments::Committer::finish)
            .map(|commitments| commitments.as_bytes().into());
        #[cfg(not(feature = "progressive-video"))]
        let groups = None;
        (sealed, groups)
    }
}
