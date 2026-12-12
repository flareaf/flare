//! The credential envelope (docs/guidelines/keys.md K2; ARCHITECTURE.md §4):
//! 142 bytes in which an identity key vouches for a device's or an agent's
//! key. The server verifies one signature and needs no MLS; `core/` carries
//! the same bytes in an MLS basic credential.
//!
//! `"FLCR"` (4) | version `1` (1) | kind, `1` device or `2` agent (1) |
//! identity key (32) | subject key (32) | not-after, u64 big-endian, `0` for
//! none (8) | signature (64) by the identity key over
//! `"flare credential v1\0"` followed by the first 78 bytes.

use ed25519_dalek::{Signature, VerifyingKey};

use super::tokens::unb64;

/// The length of an envelope.
pub const LEN: usize = 142;
/// The part the identity key signs: everything before the signature.
const SIGNED: usize = 78;
const MAGIC: &[u8] = b"FLCR";
const VERSION: u8 = 1;
/// What the signed bytes begin with, so the signature fits nothing else.
const CONTEXT: &[u8] = b"flare credential v1\0";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialKind {
    Device,
    Agent,
}

/// What an envelope says, once its signature has been verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Credential {
    pub kind: CredentialKind,
    /// The account: the key that vouches.
    pub identity_key: [u8; 32],
    /// The device's or agent's own key: the one that signs its requests.
    pub subject_key: [u8; 32],
    /// Unix seconds after which the credential no longer counts.
    pub not_after: Option<i64>,
}

/// Why an envelope was refused, named after the first field that is wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialError {
    Length,
    Magic,
    Version,
    Kind,
    Key,
    Signature,
}

/// Reads an envelope and verifies that its identity key signed it (K2).
pub fn parse(bytes: &[u8]) -> Result<Credential, CredentialError> {
    if bytes.len() != LEN {
        return Err(CredentialError::Length);
    }
    if !bytes.starts_with(MAGIC) {
        return Err(CredentialError::Magic);
    }
    if bytes[4] != VERSION {
        return Err(CredentialError::Version);
    }
    let kind = match bytes[5] {
        1 => CredentialKind::Device,
        2 => CredentialKind::Agent,
        _ => return Err(CredentialError::Kind),
    };
    let identity_key: [u8; 32] = field(bytes, 6)?;
    let subject_key: [u8; 32] = field(bytes, 38)?;
    let not_after = u64::from_be_bytes(field(bytes, 70)?);
    let signature = Signature::from_bytes(&field(bytes, SIGNED)?);

    // Both must be points on the curve: one verifies this envelope, the
    // other every request the subject will sign.
    let identity = VerifyingKey::from_bytes(&identity_key).map_err(|_| CredentialError::Key)?;
    VerifyingKey::from_bytes(&subject_key).map_err(|_| CredentialError::Key)?;

    let mut message = [0u8; CONTEXT.len() + SIGNED];
    message[..CONTEXT.len()].copy_from_slice(CONTEXT);
    message[CONTEXT.len()..].copy_from_slice(&bytes[..SIGNED]);
    identity
        .verify_strict(&message, &signature)
        .map_err(|_| CredentialError::Signature)?;

    Ok(Credential {
        kind,
        identity_key,
        subject_key,
        // A moment past the end of `i64` is later than any clock.
        not_after: (not_after != 0).then(|| i64::try_from(not_after).unwrap_or(i64::MAX)),
    })
}

/// An envelope as a JSON body carries it: base64url without padding.
pub fn parse_b64(text: &str) -> Result<Credential, CredentialError> {
    parse(&unb64(text).ok_or(CredentialError::Length)?)
}

/// The `N` bytes at `at`.
fn field<const N: usize>(bytes: &[u8], at: usize) -> Result<[u8; N], CredentialError> {
    let slice = bytes.get(at..at + N).ok_or(CredentialError::Length)?;
    slice.try_into().map_err(|_| CredentialError::Length)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The curve's base point: a key that is a point, for a signature that
    /// is not one of its.
    const POINT: [u8; 32] = [
        0x58, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66,
        0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66,
        0x66, 0x66,
    ];

    /// A well-formed envelope whose signature is 64 zero bytes.
    fn unsigned() -> Vec<u8> {
        let mut envelope = Vec::with_capacity(LEN);
        envelope.extend_from_slice(MAGIC);
        envelope.extend_from_slice(&[VERSION, 1]);
        envelope.extend_from_slice(&POINT);
        envelope.extend_from_slice(&POINT);
        envelope.extend_from_slice(&[0u8; 8 + 64]);
        envelope
    }

    fn with(at: usize, bytes: &[u8]) -> Vec<u8> {
        let mut envelope = unsigned();
        envelope[at..at + bytes.len()].copy_from_slice(bytes);
        envelope
    }

    #[test]
    fn refuses_each_malformed_envelope() {
        // Some y that is on no point of the curve: about half of them are.
        let off_curve = (2u8..=255)
            .map(|n| [n; 32])
            .find(|key| VerifyingKey::from_bytes(key).is_err())
            .unwrap_or(POINT);

        assert_eq!(parse(&unsigned()[..LEN - 1]), Err(CredentialError::Length));
        assert_eq!(parse(&with(0, b"FLCX")), Err(CredentialError::Magic));
        assert_eq!(parse(&with(4, &[2])), Err(CredentialError::Version));
        assert_eq!(parse(&with(5, &[3])), Err(CredentialError::Kind));
        assert_eq!(parse(&with(6, &off_curve)), Err(CredentialError::Key));
        assert_eq!(parse(&with(38, &off_curve)), Err(CredentialError::Key));
        assert_eq!(parse(&unsigned()), Err(CredentialError::Signature));
        assert_eq!(parse_b64("not base64url!"), Err(CredentialError::Length));
    }
}
