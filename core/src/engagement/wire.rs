//! The engagement lander and grant, signed by the sponsor's identity key,
//! and the seat a link's secret opens (docs/guidelines/envelopes.md E8;
//! docs/guidelines/agents.md A8; docs/guidelines/keys.md K13;
//! docs/guidelines/text.md T1–T3; contracts/engagement.json).

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};

use crate::agent_card::Role;
use crate::codec::{sha256, unb64url};
use crate::text::{clean_name, clean_text};

const LANDER_PREFIX: &[u8] = b"flare engagement lander v1\0";
const GRANT_PREFIX: &[u8] = b"flare engagement grant v1\0";
const SEAT_DOMAIN: &[u8] = b"flare engagement seat v1\0";
const VERSION: u8 = 1;
const HEADER_LEN: usize = 3;
const SIGNATURE_LEN: usize = 64;
pub const MAX_LANDER: usize = 4096;
pub const MAX_GRANT: usize = 1024;
pub const MAX_LIFETIME_DAYS: u8 = 30;

/// Why a reader refused a lander or a grant, in the order it checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireError {
    Length,
    Format,
    Key,
    Signature,
    /// A grant whose `closes_at` has come.
    Expired,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LanderAi {
    pub name: String,
    pub vendor: String,
}

/// What the sponsor offers (E8). After `verify_lander` names are cleaned
/// per T1 and texts per T2: never draw a field as markup.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lander {
    pub v: u8,
    pub sponsor: String,
    pub sponsor_name: String,
    pub agent_key: String,
    pub agent_label: String,
    pub ai: LanderAi,
    pub title: String,
    pub purpose: String,
    pub opener: String,
    /// `None` for plain text, `Some(1)` for format v1 (text.md T5).
    #[serde(deserialize_with = "Option::deserialize")]
    pub opener_format: Option<u8>,
    /// The identity key that alone may join.
    #[serde(deserialize_with = "Option::deserialize")]
    pub recipient: Option<String>,
    pub expires_at: u64,
    pub lifetime_days: u8,
}

impl Lander {
    pub fn sponsor_key(&self) -> Result<[u8; 32], WireError> {
        key(&self.sponsor)
    }

    pub fn agent_key(&self) -> Result<[u8; 32], WireError> {
        key(&self.agent_key)
    }

    pub fn recipient_key(&self) -> Result<Option<[u8; 32]>, WireError> {
        self.recipient.as_deref().map(key).transpose()
    }

    /// The reader's copy: names per T1, texts per T2. A name or title that
    /// cleans to nothing is not a lander anyone signed for a person.
    fn cleaned(mut self) -> Result<Lander, WireError> {
        for name in [
            &mut self.sponsor_name,
            &mut self.agent_label,
            &mut self.ai.name,
            &mut self.ai.vendor,
        ] {
            *name = clean_name(name).ok_or(WireError::Format)?;
        }
        for text in [&mut self.title, &mut self.purpose, &mut self.opener] {
            *text = clean_text(text);
        }
        if self.title.is_empty() {
            return Err(WireError::Format);
        }
        Ok(self)
    }

    fn check(&self) -> Result<VerifyingKey, WireError> {
        if self.v != VERSION
            || !(1..=MAX_LIFETIME_DAYS).contains(&self.lifetime_days)
            || self.opener_format.is_some_and(|format| format != 1)
        {
            return Err(WireError::Format);
        }
        self.agent_key()?;
        self.recipient_key()?;
        verifying_key(&self.sponsor)
    }
}

/// What admits one agent to one room (A8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    pub v: u8,
    pub agent_key: String,
    pub sponsor: String,
    /// The MLS group id, base64url.
    pub group: String,
    pub roles: Vec<Role>,
    pub closes_at: u64,
}

impl Grant {
    pub fn agent_key(&self) -> Result<[u8; 32], WireError> {
        key(&self.agent_key)
    }

    pub fn sponsor_key(&self) -> Result<[u8; 32], WireError> {
        key(&self.sponsor)
    }

    /// The MLS group id this grant names.
    pub fn group_id(&self) -> Option<Vec<u8>> {
        unb64url(&self.group).filter(|id| !id.is_empty())
    }

    /// A grant admits nothing once `now` reaches `closes_at`.
    pub fn check_open(&self, now: u64) -> Result<(), WireError> {
        if now >= self.closes_at {
            return Err(WireError::Expired);
        }
        Ok(())
    }

    fn check(&self) -> Result<VerifyingKey, WireError> {
        if self.v != VERSION
            || self.closes_at == 0
            || self.group_id().is_none()
            || self.roles.is_empty()
            || self
                .roles
                .iter()
                .enumerate()
                .any(|(i, role)| self.roles[..i].contains(role))
        {
            return Err(WireError::Format);
        }
        self.agent_key()?;
        verifying_key(&self.sponsor)
    }
}

/// The lander's wire, signed by `sponsor`, which must be the key it names.
pub fn sign_lander(sponsor: &SigningKey, lander: &Lander) -> Result<Vec<u8>, WireError> {
    if lander.check()? != sponsor.verifying_key() {
        return Err(WireError::Key);
    }
    lander.clone().cleaned()?;
    sign(LANDER_PREFIX, MAX_LANDER, sponsor, lander)
}

/// Checks a lander's wire and gives the cleaned lander and its sponsor key.
pub fn verify_lander(bytes: &[u8]) -> Result<(Lander, [u8; 32]), WireError> {
    let (json, signed, signature) = split(bytes, MAX_LANDER)?;
    let lander: Lander = serde_json::from_slice(json).map_err(|_| WireError::Format)?;
    let sponsor = lander.check()?;
    let lander = lander.cleaned()?;
    check_signature(LANDER_PREFIX, &sponsor, signed, signature)?;
    Ok((lander, sponsor.to_bytes()))
}

/// The room's `lander_digest`: SHA-256 of the lander's whole wire.
pub fn lander_digest(wire: &[u8]) -> [u8; 32] {
    sha256(wire)
}

/// The grant's wire, signed by `sponsor`, which must be the key it names.
pub fn sign_grant(sponsor: &SigningKey, grant: &Grant) -> Result<Vec<u8>, WireError> {
    if grant.check()? != sponsor.verifying_key() {
        return Err(WireError::Key);
    }
    sign(GRANT_PREFIX, MAX_GRANT, sponsor, grant)
}

/// Checks a grant's wire and signature, not its time: see `Grant::check_open`.
pub fn verify_grant(bytes: &[u8]) -> Result<(Grant, [u8; 32]), WireError> {
    let (json, signed, signature) = split(bytes, MAX_GRANT)?;
    let grant: Grant = serde_json::from_slice(json).map_err(|_| WireError::Format)?;
    let sponsor = grant.check()?;
    check_signature(GRANT_PREFIX, &sponsor, signed, signature)?;
    Ok((grant, sponsor.to_bytes()))
}

/// K13: the room's `seat` for a link's 32-byte secret. The joiner's
/// external commit carries the same 32 bytes as its authenticated data.
pub fn seat(secret: &[u8; 32]) -> [u8; 32] {
    let mut input = [0; SEAT_DOMAIN.len() + 32];
    input[..SEAT_DOMAIN.len()].copy_from_slice(SEAT_DOMAIN);
    input[SEAT_DOMAIN.len()..].copy_from_slice(secret);
    sha256(&input)
}

fn sign(
    prefix: &[u8],
    max: usize,
    key: &SigningKey,
    value: &impl Serialize,
) -> Result<Vec<u8>, WireError> {
    let json = serde_json::to_vec(value).map_err(|_| WireError::Format)?;
    let len = u16::try_from(json.len()).map_err(|_| WireError::Length)?;
    if HEADER_LEN + json.len() + SIGNATURE_LEN > max {
        return Err(WireError::Length);
    }
    let mut wire = Vec::with_capacity(HEADER_LEN + json.len() + SIGNATURE_LEN);
    wire.push(VERSION);
    wire.extend_from_slice(&len.to_be_bytes());
    wire.extend_from_slice(&json);
    let signature = key.sign(&domain(prefix, &wire));
    wire.extend_from_slice(&signature.to_bytes());
    Ok(wire)
}

/// The JSON, every byte before the signature, and the signature.
type Parts<'a> = (&'a [u8], &'a [u8], &'a [u8]);

fn split(bytes: &[u8], max: usize) -> Result<Parts<'_>, WireError> {
    if !(HEADER_LEN + SIGNATURE_LEN..=max).contains(&bytes.len()) {
        return Err(WireError::Length);
    }
    let len = usize::from(u16::from_be_bytes([bytes[1], bytes[2]]));
    if bytes.len() != HEADER_LEN + len + SIGNATURE_LEN {
        return Err(WireError::Length);
    }
    if bytes[0] != VERSION {
        return Err(WireError::Format);
    }
    let (signed, signature) = bytes.split_at(HEADER_LEN + len);
    Ok((&signed[HEADER_LEN..], signed, signature))
}

fn check_signature(
    prefix: &[u8],
    sponsor: &VerifyingKey,
    signed: &[u8],
    signature: &[u8],
) -> Result<(), WireError> {
    let signature = Signature::from_slice(signature).map_err(|_| WireError::Signature)?;
    sponsor
        .verify_strict(&domain(prefix, signed), &signature)
        .map_err(|_| WireError::Signature)
}

fn domain(prefix: &[u8], signed: &[u8]) -> Vec<u8> {
    let mut message = Vec::with_capacity(prefix.len() + signed.len());
    message.extend_from_slice(prefix);
    message.extend_from_slice(signed);
    message
}

fn key(text: &str) -> Result<[u8; 32], WireError> {
    unb64url(text)
        .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
        .ok_or(WireError::Key)
}

fn verifying_key(text: &str) -> Result<VerifyingKey, WireError> {
    VerifyingKey::from_bytes(&key(text)?).map_err(|_| WireError::Key)
}
