//! A Welcome's detached encrypted ratchet tree (0xF1A3; docs/guidelines/
//! delivery.md D21; ARCHITECTURE.md §5, §7; roadmap decision 20).

use std::path::Path;

use openmls::extensions::{Extension, Extensions, UnknownExtension};
use openmls::messages::group_info::GroupInfo;
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use super::{MlsError, ext::TREE_BLOB};

const INLINE_MAX: usize = 262_144;
/// The tree of 1,000 leaves plus a margin for the direct paths (D20–D21).
pub(crate) const MAX_TREE: u64 = 4 * 1024 * 1024;

#[derive(PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TreeBlob {
    pub blob_id: String,
    #[serde(with = "key_b64")]
    pub key: [u8; 32],
    pub len: u64,
}

impl Drop for TreeBlob {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

impl TreeBlob {
    pub(super) fn extension(&self) -> Result<Extension, MlsError> {
        let bytes = serde_json::to_vec(self).map_err(|_| MlsError::Message)?;
        Ok(Extension::Unknown(TREE_BLOB, UnknownExtension(bytes)))
    }

    pub(super) fn read(extensions: &Extensions<GroupInfo>) -> Result<Option<Self>, MlsError> {
        let Some(extension) = extensions.unknown(TREE_BLOB) else {
            return Ok(None);
        };
        // This GroupInfo has not been authenticated yet. Bound what it can ask
        // us to fetch; MLS checks the staged tree against its signed hash.
        if extension.0.len() > 512 || extensions.ratchet_tree().is_some() {
            return Err(MlsError::Message);
        }
        let blob: Self = serde_json::from_slice(&extension.0).map_err(|_| MlsError::Message)?;
        if !(1..=MAX_TREE).contains(&blob.len)
            || !(1..=128).contains(&blob.blob_id.len())
            || !blob.blob_id.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err(MlsError::Message);
        }
        Ok(Some(blob))
    }
}

pub(crate) fn inline_max(_data_dir: &Path) -> usize {
    #[cfg(debug_assertions)]
    if let Some(limit) = std::fs::read_to_string(_data_dir.join("test-tree-inline-max"))
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .filter(|limit| (1..=INLINE_MAX).contains(limit))
    {
        return limit;
    }
    INLINE_MAX
}

mod key_b64 {
    use serde::{Deserialize, Deserializer, Serializer, de::Error as _};
    use zeroize::Zeroizing;

    use crate::codec::{b64url, unb64url};

    pub fn serialize<S>(key: &[u8; 32], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&Zeroizing::new(b64url(key)))
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<[u8; 32], D::Error>
    where
        D: Deserializer<'de>,
    {
        let text = Zeroizing::new(String::deserialize(deserializer)?);
        let Some(bytes) = unb64url(&text).map(Zeroizing::new) else {
            return Err(D::Error::custom("invalid tree key"));
        };
        bytes
            .as_slice()
            .try_into()
            .map_err(|_| D::Error::custom("invalid tree key length"))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn descriptor(len: u64) -> TreeBlob {
        TreeBlob {
            blob_id: "blob@localhost:4181".into(),
            key: [1; 32],
            len,
        }
    }

    #[test]
    fn a_tree_blob_round_trips() {
        let blob = descriptor(MAX_TREE);
        let extensions = Extensions::single(blob.extension().unwrap()).unwrap();
        assert!(
            TreeBlob::read(&extensions)
                .unwrap()
                .is_some_and(|read| read == blob)
        );
    }

    #[test]
    fn an_oversized_len_is_refused() {
        for len in [0, MAX_TREE + 1] {
            let extensions = Extensions::single(descriptor(len).extension().unwrap()).unwrap();
            assert!(matches!(
                TreeBlob::read(&extensions),
                Err(MlsError::Message)
            ));
        }
    }

    #[test]
    fn two_builds_of_one_change_have_one_tree_length() {
        use crate::mls::{Change, GroupState, Mls};
        use ed25519_dalek::SigningKey;

        let device = |id, leaf| {
            Mls::new(
                &SigningKey::from_bytes(&[id; 32]),
                &SigningKey::from_bytes(&[leaf; 32]),
                Vec::new(),
            )
            .unwrap()
        };
        let a = device(1, 2);
        let b = device(3, 4);
        let c = device(5, 6);
        let state = GroupState::new("Shared group", &a.identity, 3);
        let mut group = a.create_group(Some(&state), "creator@cell.test").unwrap();
        let adds = [&b, &c].map(|other| {
            let (bytes, _) = other.key_package(false).unwrap();
            (
                a.claimed_person_package(&bytes, &other.identity).unwrap(),
                crate::tokens::key_package_ref(&bytes, "cell.test"),
            )
        });
        let change = Change {
            adds: adds.into(),
            ..Change::default()
        };
        let inline = a.commit(&mut group, &change).unwrap().welcome.unwrap();
        let len = a.pending_tree_len(&group).unwrap();
        group.clear_pending_commit(a.storage()).unwrap();
        let desc = descriptor(len);
        let detached = a
            .commit_with_tree(&mut group, &change, Some(&desc), None)
            .unwrap()
            .welcome
            .unwrap();
        let tree = a.pending_tree(&group).unwrap();
        assert_eq!(tree.len() as u64, len);
        assert!(detached.len() < inline.len());
        assert!(
            b.welcome_tree_blob(&detached)
                .unwrap()
                .is_some_and(|value| value == desc)
        );
        b.rollback().unwrap();
        let (joined, _, _) = c.join(&detached, Some(&tree)).unwrap();
        assert_eq!(joined.members().count(), 3);
    }
}
