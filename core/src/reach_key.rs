//! Blind contact reach slots and recoverable grant secrets (keys.md K3;
//! ARCHITECTURE.md §4, §7). The cell gets an opaque slot and a secret
//! hash, never the peer key. Both live devices can recover a grant after
//! a lost creation reply by fetching its random selector.

use hkdf::HkdfExtract;
use sha2::Sha256;
use zeroize::Zeroizing;

use crate::codec::b64url;
use crate::tokens::ContactToken;

pub(crate) struct ReachKey(Zeroizing<[u8; 32]>);

impl ReachKey {
    pub(crate) fn new(seed: &[u8; 32]) -> Self {
        let mut extract = HkdfExtract::<Sha256>::new(Some(b"flare reach account key v1"));
        extract.input_ikm(seed);
        Self(Zeroizing::new(extract.finalize().0.into()))
    }

    pub(crate) fn slot(&self, peer: &[u8; 32]) -> String {
        b64url(self.derive(b"slot", peer, b"").as_slice())
    }

    pub(crate) fn grant(&self, peer: &[u8; 32], selector: &str, host: &str) -> ContactToken {
        ContactToken {
            selector: selector.to_owned(),
            host: host.to_owned(),
            secret: b64url(self.derive(b"grant", peer, selector.as_bytes()).as_slice()),
        }
    }

    fn derive(&self, purpose: &[u8], peer: &[u8; 32], selector: &[u8]) -> Zeroizing<[u8; 32]> {
        let mut extract = HkdfExtract::<Sha256>::new(Some(self.0.as_slice()));
        extract.input_ikm(purpose);
        extract.input_ikm(b"\0");
        extract.input_ikm(peer);
        extract.input_ikm(selector);
        Zeroizing::new(extract.finalize().0.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_devices_recover_only_the_same_contact_and_selector() {
        let a = ReachKey::new(&[1; 32]);
        let b = ReachKey::new(&[1; 32]);
        let other = ReachKey::new(&[2; 32]);
        let peer = [3; 32];
        let grant =
            |key: &ReachKey, peer: &[u8; 32], selector| key.grant(peer, selector, "cell.test");
        let first = grant(&a, &peer, "first");
        assert_eq!(a.slot(&peer), b.slot(&peer));
        assert_ne!(a.slot(&peer), other.slot(&peer));
        assert_ne!(a.slot(&peer), a.slot(&[4; 32]));
        assert_eq!(first, grant(&b, &peer, "first"));
        assert_ne!(first.secret, grant(&a, &peer, "second").secret);
        assert_ne!(first.secret, grant(&a, &[4; 32], "first").secret);
        assert_ne!(first.secret, a.slot(&peer));
    }
}
