//! Host keychain items: an agent has its own signing and SQLCipher keys,
//! never a person's identity key (ARCHITECTURE.md §6; envelopes.md E2, E3).

use ed25519_dalek::SigningKey;
use rand::rngs::OsRng;
use zeroize::Zeroizing;

use crate::codec::random;

pub(crate) const AGENT_ITEM: &str = "agent";
pub(crate) const TOKEN_ITEM: &str = "agent_token";
const VERSION: u8 = 1;
const LEN: usize = 1 + 2 * 32;

pub(crate) struct AgentVault {
    pub store_key: Zeroizing<[u8; 32]>,
    pub device: SigningKey,
}

impl AgentVault {
    pub fn generate() -> Self {
        Self {
            store_key: Zeroizing::new(random()),
            device: SigningKey::generate(&mut OsRng),
        }
    }

    pub fn encode(&self) -> Zeroizing<Vec<u8>> {
        let mut bytes = Zeroizing::new(Vec::with_capacity(LEN));
        bytes.push(VERSION);
        bytes.extend_from_slice(self.store_key.as_slice());
        bytes.extend_from_slice(self.device.as_bytes());
        bytes
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != LEN || bytes[0] != VERSION {
            return None;
        }
        let store_key = Zeroizing::new(bytes[1..33].try_into().ok()?);
        let device = SigningKey::from_bytes(bytes[33..].try_into().ok()?);
        Some(Self { store_key, device })
    }
}

#[cfg(test)]
mod tests {
    use super::AgentVault;
    use crate::vault::Vault;

    #[test]
    fn an_agent_vault_reads_back_and_refuses_a_persons() {
        let vault = AgentVault::generate();
        let mut bytes = vault.encode();
        assert!(AgentVault::decode(&bytes).is_some_and(|opened| {
            opened.store_key == vault.store_key && opened.device == vault.device
        }));
        bytes[0] = 2;
        assert!(AgentVault::decode(&bytes).is_none());
        assert!(AgentVault::decode(&Vault::generate().encode()).is_none());
    }
}
