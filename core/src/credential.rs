//! Credential envelopes: an identity key vouching for a device's or an
//! agent's key, 142 bytes (contracts/credential.json; docs/guidelines/keys.md
//! K2; docs/guidelines/envelopes.md E4). The same bytes are the whole
//! identity of the leaf's MLS BasicCredential.

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};

pub const LEN: usize = 142;
const MAGIC: &[u8; 4] = b"FLCR";
const VERSION: u8 = 1;
const SIGNED_PREFIX: &[u8; 20] = b"flare credential v1\0";
const SIGNED_LEN: usize = 78;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Device,
    Agent,
}

impl Kind {
    fn byte(self) -> u8 {
        match self {
            Kind::Device => 1,
            Kind::Agent => 2,
        }
    }
}

/// What a verified envelope says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Envelope {
    pub kind: Kind,
    pub identity_key: [u8; 32],
    pub subject_key: [u8; 32],
    /// Unix seconds; `None` for no end.
    pub not_after: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialError {
    Length,
    Format,
    Key,
    Signature,
}

/// The envelope `identity` signs for `subject`.
pub fn build(
    identity: &SigningKey,
    subject: &VerifyingKey,
    kind: Kind,
    not_after: Option<u64>,
) -> Vec<u8> {
    let mut envelope = Vec::with_capacity(LEN);
    envelope.extend_from_slice(MAGIC);
    envelope.push(VERSION);
    envelope.push(kind.byte());
    envelope.extend_from_slice(identity.verifying_key().as_bytes());
    envelope.extend_from_slice(subject.as_bytes());
    envelope.extend_from_slice(&not_after.unwrap_or(0).to_be_bytes());
    let signature = identity.sign(&signed_bytes(&envelope));
    envelope.extend_from_slice(&signature.to_bytes());
    envelope
}

/// Parses `bytes` and checks that the identity key in it signed it (K2).
pub fn verify(bytes: &[u8]) -> Result<Envelope, CredentialError> {
    let envelope = read(bytes)?;
    let (head, signature) = bytes.split_at(SIGNED_LEN);
    let identity =
        VerifyingKey::from_bytes(&envelope.identity_key).map_err(|_| CredentialError::Key)?;
    VerifyingKey::from_bytes(&envelope.subject_key).map_err(|_| CredentialError::Key)?;
    let signature = Signature::from_slice(signature).map_err(|_| CredentialError::Signature)?;
    identity
        .verify_strict(&signed_bytes(head), &signature)
        .map_err(|_| CredentialError::Signature)?;
    Ok(envelope)
}

/// Shape only. The MLS roster uses this on leaves it has already verified.
pub(crate) fn read(bytes: &[u8]) -> Result<Envelope, CredentialError> {
    if bytes.len() != LEN {
        return Err(CredentialError::Length);
    }
    let head = &bytes[..SIGNED_LEN];
    if &head[..4] != MAGIC || head[4] != VERSION {
        return Err(CredentialError::Format);
    }
    let kind = match head[5] {
        1 => Kind::Device,
        2 => Kind::Agent,
        _ => return Err(CredentialError::Format),
    };
    let identity_key = key_at(head, 6)?;
    let subject_key = key_at(head, 38)?;
    let mut not_after = [0u8; 8];
    not_after.copy_from_slice(&head[70..78]);
    let not_after = u64::from_be_bytes(not_after);
    Ok(Envelope {
        kind,
        identity_key,
        subject_key,
        not_after: (not_after != 0).then_some(not_after),
    })
}

fn key_at(head: &[u8], at: usize) -> Result<[u8; 32], CredentialError> {
    head.get(at..at + 32)
        .and_then(|slice| <[u8; 32]>::try_from(slice).ok())
        .ok_or(CredentialError::Format)
}

fn signed_bytes(head: &[u8]) -> Vec<u8> {
    let mut signed = Vec::with_capacity(SIGNED_PREFIX.len() + SIGNED_LEN);
    signed.extend_from_slice(SIGNED_PREFIX);
    signed.extend_from_slice(&head[..SIGNED_LEN.min(head.len())]);
    signed
}
