//! HPKE base mode (RFC 9180), DHKEM(X25519)/HKDF-SHA256/ChaCha20-Poly1305,
//! to an Ed25519 key mapped to X25519: linking and requests to connect
//! (docs/guidelines/envelopes.md E3; roadmap decision 27).

use ed25519_dalek::{SigningKey, VerifyingKey};
use hpke_rs::hpke_types::{AeadAlgorithm, KdfAlgorithm, KemAlgorithm};
use hpke_rs::{Hpke, HpkePrivateKey, HpkePublicKey, Mode};
use hpke_rs_libcrux::HpkeLibcrux;
use zeroize::Zeroizing;

const ENC: usize = 32;
pub(crate) const OVERHEAD: usize = ENC + 16;

fn hpke() -> Hpke<HpkeLibcrux> {
    Hpke::new(
        Mode::Base,
        KemAlgorithm::DhKem25519,
        KdfAlgorithm::HkdfSha256,
        AeadAlgorithm::ChaCha20Poly1305,
    )
}

/// `enc ‖ ciphertext` for the holder of the Ed25519 key.
pub(crate) fn seal_to(ed_public: &[u8; 32], info: &[u8], plain: &[u8]) -> Option<Vec<u8>> {
    let key = VerifyingKey::from_bytes(ed_public)
        .ok()
        .filter(|key| !key.is_weak())?;
    let point = key.to_montgomery();
    // The Montgomery coordinate drops the Edwards sign. Check the recovered
    // point is the canonical encoding of a point in the prime-order subgroup.
    let edwards = point.to_edwards(ed_public[31] >> 7)?;
    if edwards.compress().as_bytes() != ed_public || !edwards.is_torsion_free() {
        return None;
    }
    let public = HpkePublicKey::new(point.to_bytes().to_vec());
    let (mut enc, mut body) = hpke()
        .seal(&public, info, &[], plain, None, None, None)
        .ok()?;
    enc.append(&mut body);
    Some(enc)
}

pub(crate) fn open_with(
    key: &SigningKey,
    info: &[u8],
    sealed: &[u8],
) -> Option<Zeroizing<Vec<u8>>> {
    open_with_scalar(&Zeroizing::new(key.to_scalar_bytes()), info, sealed)
}

pub(crate) fn open_with_scalar(
    scalar: &[u8; 32],
    info: &[u8],
    sealed: &[u8],
) -> Option<Zeroizing<Vec<u8>>> {
    let (enc, body) = sealed.split_at_checked(ENC)?;
    // HpkePrivateKey takes ownership of the heap copy and wipes it on drop.
    let private = HpkePrivateKey::from(scalar.as_slice());
    hpke()
        .open(enc, &private, info, &[], body, None, None, None)
        .ok()
        .map(Zeroizing::new)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_opens_only_with_its_key_and_context() -> Result<(), &'static str> {
        let key = SigningKey::from_bytes(&[7; 32]);
        let other = SigningKey::from_bytes(&[8; 32]);
        let public = key.verifying_key().to_bytes();
        let mut sealed = seal_to(&public, b"offer", b"private").ok_or("seal failed")?;
        assert!(open_with(&other, b"offer", &sealed).is_none());
        assert!(open_with(&key, b"request", &sealed).is_none());
        assert_eq!(
            open_with(&key, b"offer", &sealed)
                .ok_or("open failed")?
                .as_slice(),
            b"private",
        );
        *sealed.last_mut().ok_or("missing tag")? ^= 1;
        assert!(open_with(&key, b"offer", &sealed).is_none());
        Ok(())
    }

    #[test]
    fn seal_refuses_the_identity_point() {
        let mut weak = [0; 32];
        weak[0] = 1;
        assert!(seal_to(&weak, b"offer", b"private").is_none());
    }
}
