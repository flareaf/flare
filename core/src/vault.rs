//! The account's store, identity and device secrets are one keychain item
//! (ARCHITECTURE.md C1, D3, D6; docs/guidelines/envelopes.md E2–E3; roadmap
//! decision 29).

use ed25519_dalek::SigningKey;
use zeroize::Zeroizing;

use crate::codec::random;

/// The keychain item's name.
pub(crate) const ITEM: &str = "account";
const VERSION: u8 = 4;
/// Versions 1 and 4: store key, identity, device.
const LEN_V1: usize = 1 + 32 * 3;
/// Version 2 also carried a recovery key, which a load drops.
const LEN_V2: usize = 1 + 32 * 4;

/// Whether a bounded keychain read may contain a supported vault. Decoding
/// still checks the version byte against the exact length.
pub fn valid_encoded_len(len: usize) -> bool {
    matches!(len, LEN_V1 | LEN_V2)
}

pub(crate) struct Vault {
    pub store_key: Zeroizing<[u8; 32]>,
    pub identity: SigningKey,
    pub device: SigningKey,
}

pub(crate) enum Decoded {
    Current(Vault),
    /// Read from an older shape; normal load must complete the rewrite.
    Upgraded(Vault),
}

impl Decoded {
    pub(crate) fn into_vault(self) -> Vault {
        match self {
            Self::Current(vault) | Self::Upgraded(vault) => vault,
        }
    }
}

impl Vault {
    pub(crate) fn generate() -> Vault {
        Vault {
            store_key: Zeroizing::new(random::<32>()),
            identity: SigningKey::from_bytes(&random::<32>()),
            device: SigningKey::from_bytes(&random::<32>()),
        }
    }

    pub(crate) fn linked(identity_seed: &[u8; 32], device: SigningKey) -> Self {
        Self {
            store_key: Zeroizing::new(random()),
            identity: SigningKey::from_bytes(identity_seed),
            device,
        }
    }

    pub(crate) fn encode(&self) -> Zeroizing<Vec<u8>> {
        let mut bytes = Zeroizing::new(Vec::with_capacity(LEN_V1));
        bytes.push(VERSION);
        bytes.extend_from_slice(self.store_key.as_slice());
        bytes.extend_from_slice(self.identity.as_bytes());
        bytes.extend_from_slice(self.device.as_bytes());
        bytes
    }

    pub(crate) fn decode(bytes: &[u8]) -> Option<Decoded> {
        let current = match (bytes.first().copied(), bytes.len()) {
            (Some(VERSION), LEN_V1) => true,
            (Some(1), LEN_V1) | (Some(2), LEN_V2) => false,
            _ => return None,
        };
        let seed = |at: usize| -> Option<&[u8; 32]> { bytes.get(at..at + 32)?.try_into().ok() };
        let vault = Self {
            store_key: Zeroizing::new(*seed(1)?),
            identity: SigningKey::from_bytes(seed(33)?),
            device: SigningKey::from_bytes(seed(65)?),
        };
        Some(if current {
            Decoded::Current(vault)
        } else {
            Decoded::Upgraded(vault)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn same(read: &Vault, vault: &Vault) -> bool {
        read.store_key == vault.store_key
            && read.identity == vault.identity
            && read.device == vault.device
    }

    #[test]
    fn a_linked_vault_keeps_the_identity_with_a_new_store_key() {
        let old = Vault::generate();
        let device = SigningKey::from_bytes(&random());
        let linked = Vault::linked(old.identity.as_bytes(), device.clone());
        assert_ne!(old.store_key.as_slice(), linked.store_key.as_slice());
        assert!(
            matches!(Vault::decode(&linked.encode()), Some(Decoded::Current(read))
            if read.identity == old.identity && read.device == device)
        );
    }

    #[test]
    fn a_vault_reads_back_and_refuses_another_shape() {
        let vault = Vault::generate();
        let mut encoded = vault.encode();
        assert_eq!(encoded.len(), LEN_V1);
        assert!(valid_encoded_len(encoded.len()));
        assert!(
            matches!(Vault::decode(&encoded), Some(Decoded::Current(read)) if same(&read, &vault))
        );
        assert!(!valid_encoded_len(encoded.len() - 1));
        assert!(Vault::decode(&encoded[1..]).is_none());

        encoded[0] = 1;
        assert!(
            matches!(Vault::decode(&encoded), Some(Decoded::Upgraded(read)) if same(&read, &vault))
        );

        let mut v2 = Zeroizing::new(encoded.to_vec());
        v2[0] = 2;
        v2.extend_from_slice(&[9; 32]);
        assert!(valid_encoded_len(v2.len()));
        assert!(matches!(Vault::decode(&v2), Some(Decoded::Upgraded(read)) if same(&read, &vault)));
        assert!(Vault::decode(&v2[..LEN_V1]).is_none());

        v2[0] = 3;
        assert!(Vault::decode(&v2).is_none());
        encoded[0] = 3;
        assert!(Vault::decode(&encoded).is_none());
        encoded[0] = VERSION;
        v2[0] = VERSION;
        assert!(Vault::decode(&v2).is_none());
        encoded[0] = VERSION + 1;
        assert!(Vault::decode(&encoded).is_none());
    }
}
