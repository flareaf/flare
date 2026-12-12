//! A seed forwards the original account-device signature, not an asserted
//! writer or a replacement timestamp (D5, D12; envelopes.md E1, E4).

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};

use crate::codec::{b64url, unb64url};
use crate::content::SyncSetting;
use crate::credential::{self, Kind};

const DOMAIN: &[u8] = b"flare own setting v1\0";

pub(super) fn valid(key: &str, value: &str) -> bool {
    (1..=64).contains(&key.len())
        && key
            .bytes()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == b'_')
        && value.len() <= 1_024
}

fn signed_bytes(key: &str, value: &str, at: u64) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(DOMAIN.len() + 9 + key.len() + value.len());
    bytes.extend_from_slice(DOMAIN);
    bytes.extend_from_slice(&at.to_be_bytes());
    bytes.push(key.len() as u8);
    bytes.extend_from_slice(key.as_bytes());
    bytes.extend_from_slice(value.as_bytes());
    bytes
}

pub(super) fn sign(
    key: &str,
    value: &str,
    at: u64,
    envelope: &[u8],
    device: &SigningKey,
) -> SyncSetting {
    let signature = device.sign(&signed_bytes(key, value, at));
    SyncSetting {
        value: value.to_owned(),
        at,
        credential: b64url(envelope),
        signature: b64url(&signature.to_bytes()),
    }
}

/// The current MLS sender is independently checked. A forwarded setting
/// must also prove the original writer was an own device and signed this
/// exact key, value and order stamp. No header supplies authority.
pub(crate) fn verify(identity: &[u8; 32], key: &str, setting: &SyncSetting) -> Option<[u8; 32]> {
    if !valid(key, &setting.value) || !(1..=i64::MAX as u64).contains(&setting.at) {
        return None;
    }
    let envelope = credential::verify(&unb64url(&setting.credential)?).ok()?;
    if envelope.identity_key != *identity || envelope.kind != Kind::Device {
        return None;
    }
    let writer = VerifyingKey::from_bytes(&envelope.subject_key).ok()?;
    let signature = Signature::from_slice(&unb64url(&setting.signature)?).ok()?;
    writer
        .verify_strict(&signed_bytes(key, &setting.value, setting.at), &signature)
        .ok()?;
    Some(envelope.subject_key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_original_own_writer_can_attest_to_the_version() {
        let account = SigningKey::from_bytes(&[1; 32]);
        let device = SigningKey::from_bytes(&[2; 32]);
        let envelope = credential::build(&account, &device.verifying_key(), Kind::Device, None);
        let mut setting = sign("receipts", "off", 24, &envelope, &device);
        assert_eq!(
            verify(account.verifying_key().as_bytes(), "receipts", &setting),
            Some(device.verifying_key().to_bytes())
        );
        assert!(verify(account.verifying_key().as_bytes(), "previews", &setting).is_none());
        setting.at += 1;
        assert!(verify(account.verifying_key().as_bytes(), "receipts", &setting).is_none());
    }
}
