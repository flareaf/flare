//! Private pairing messages (docs/guidelines/agents.md A3, A5; docs/guidelines/text.md T1, T3;
//! tmp/flare-backend/audit/m6-security.md C2).
//!
//! Details are `0x01 || Ta[64] || seal(JSON || signature[64])`. The host's
//! Ed25519 signature covers `b"flare pairing host details v1\0" || id_len:u64be
//! || id_utf8 || exact_JSON`. The length separates the id from the JSON.
//! The reply is `0x01 || seal(JSON)`. Both seals use the Task 22 direction,
//! exact pairing id as AAD and a fresh nonce. Private card bytes travel only
//! in the sealed reply; the host's signing key never crosses either boundary.

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::agent_card::{self, AgentCard, MAX_CARD, MAX_CHATS};
use crate::clock::rfc3339;
use crate::codec::{b64url, unb64url};
use crate::credential::{self, Envelope, Kind};
use crate::pake::{HostStart, PakeError, PakeSession, Seal, host_finish};
use crate::text::{clean_name, plain_token};

const VERSION: u8 = 1;
const HOST_TAG_BYTES: usize = 64;
const SIGNATURE_BYTES: usize = 64;
const SIGNING_DOMAIN: &[u8] = b"flare pairing host details v1\0";
const SEAL_OVERHEAD: usize = 12 + 16;
const MAX_DETAILS_BYTES: usize = 16 * 1024;
const MAX_REPLY_BYTES: usize = 4096;
const CHAT_NAME_BYTES: usize = 40;
const DAY: u64 = 86_400;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PayloadError {
    Pake(PakeError),
    Format,
    Limit,
    Signature,
    Binding,
}

impl From<PakeError> for PayloadError {
    fn from(error: PakeError) -> Self {
        Self::Pake(error)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostAi {
    pub name: String,
    pub vendor: String,
}

#[derive(Clone)]
pub struct HostMetadata {
    pub label: String,
    pub machine: String,
    pub os: String,
    pub ai: Option<HostAi>,
    /// The claimed app document URL. The sponsor must verify it independently.
    pub asserted_url: Option<String>,
}

#[derive(Clone)]
pub struct HostDetails {
    pub agent_key: [u8; 32],
    pub metadata: HostMetadata,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DetailsJson {
    agent_key: String,
    label: String,
    machine: String,
    os: String,
    ai: Option<HostAi>,
    // The wire name describes what a separate remote-app flow may
    // establish. This payload does not do that; it only carries the assertion.
    proven_url: Option<String>,
}

/// Consumes the pending host state and runs the sponsor confirmation before
/// producing anything that the host can send.
pub fn seal_details(
    start: HostStart,
    answer: &[u8],
    pairing_id: &str,
    signer: &SigningKey,
    metadata: HostMetadata,
) -> Result<(PakeSession, Vec<u8>), PayloadError> {
    let session = host_finish(start, answer)?;
    let metadata = clean_metadata(metadata)?;
    let details = DetailsJson {
        agent_key: b64url(signer.verifying_key().as_bytes()),
        label: metadata.label,
        machine: metadata.machine,
        os: metadata.os,
        ai: metadata.ai,
        proven_url: metadata.asserted_url,
    };
    let mut signed = details_signing_prefix(pairing_id, 0);
    let json_at = signed.len();
    serde_json::to_writer(&mut signed, &details).map_err(|_| PayloadError::Format)?;
    let overhead = 1 + HOST_TAG_BYTES + SEAL_OVERHEAD;
    let wire_len = overhead + SIGNATURE_BYTES + signed.len() - json_at;
    if wire_len > MAX_DETAILS_BYTES {
        return Err(PayloadError::Limit);
    }
    let signature = signer.sign(&signed);
    signed.extend_from_slice(&signature.to_bytes());
    let sealed = session.seal(Seal::Details, pairing_id, &signed[json_at..])?;
    let mut wire = Vec::with_capacity(wire_len);
    wire.push(VERSION);
    wire.extend_from_slice(&session.host_tag());
    wire.extend_from_slice(&sealed);
    Ok((session, wire))
}

/// Confirms the exact Ta before decrypting or examining the host metadata.
/// Only the key which verifies the signature, not a key asserted by the cell,
/// may be used as the subject of the sponsor's credential.
pub fn open_details(
    session: &PakeSession,
    pairing_id: &str,
    wire: &[u8],
) -> Result<HostDetails, PayloadError> {
    let body = frame(wire, MAX_DETAILS_BYTES)?;
    let (tag, sealed) = body
        .split_first_chunk::<HOST_TAG_BYTES>()
        .ok_or(PayloadError::Format)?;
    session.check_host(tag)?;
    let signed = session.open(Seal::Details, pairing_id, sealed)?;
    let (json, signature) = signed
        .split_last_chunk::<SIGNATURE_BYTES>()
        .ok_or(PayloadError::Format)?;
    let details: DetailsJson = parse_exact(json)?;
    let agent_key = unb64url(&details.agent_key)
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or(PayloadError::Signature)?;
    VerifyingKey::from_bytes(&agent_key)
        .and_then(|key| {
            let mut signed = details_signing_prefix(pairing_id, json.len());
            signed.extend_from_slice(json);
            key.verify_strict(&signed, &Signature::from_bytes(signature))
        })
        .map_err(|_| PayloadError::Signature)?;
    let metadata = clean_metadata(HostMetadata {
        label: details.label,
        machine: details.machine,
        os: details.os,
        ai: details.ai,
        asserted_url: details.proven_url,
    })?;
    Ok(HostDetails {
        agent_key,
        metadata,
    })
}

fn details_signing_prefix(pairing_id: &str, json_capacity: usize) -> Vec<u8> {
    let len = (pairing_id.len() as u64).to_be_bytes();
    let mut bytes =
        Vec::with_capacity(SIGNING_DOMAIN.len() + len.len() + pairing_id.len() + json_capacity);
    bytes.extend_from_slice(SIGNING_DOMAIN);
    bytes.extend_from_slice(&len);
    bytes.extend_from_slice(pairing_id.as_bytes());
    bytes
}

fn clean_metadata(mut metadata: HostMetadata) -> Result<HostMetadata, PayloadError> {
    metadata.label = name(&metadata.label)?;
    metadata.machine = name(&metadata.machine)?;
    metadata.os = name(&metadata.os)?;
    if let Some(ai) = &mut metadata.ai {
        ai.name = name(&ai.name)?;
        ai.vendor = name(&ai.vendor)?;
    }
    if let Some(url) = &metadata.asserted_url {
        check_asserted_url(url)?;
    }
    Ok(metadata)
}

fn check_asserted_url(raw: &str) -> Result<(), PayloadError> {
    if !plain_token(raw) {
        return Err(PayloadError::Format);
    }
    let url = reqwest::Url::parse(raw).map_err(|_| PayloadError::Format)?;
    let eligible = raw.starts_with("https://")
        || (raw.starts_with("http://")
            && matches!(url.host_str(), Some("127.0.0.1" | "localhost")));
    if !eligible
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(PayloadError::Format);
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplyJson {
    credential: String,
    card: String,
    approved_on: String,
    chat_names: Vec<String>,
    until: String,
}

/// Only returned after checking both signatures and binding them to this host.
/// Keep the exact bytes for MLS and use the parsed values for policy/display.
pub struct VerifiedReply {
    pub credential_bytes: Vec<u8>,
    pub card_bytes: Vec<u8>,
    pub envelope: Envelope,
    pub card: AgentCard,
    pub approved_on: String,
    pub chat_names: Vec<String>,
    pub until: String,
}

/// Sponsor-side encoding. `until` is the expiry's UTC date (`YYYY-MM-DD`).
/// Chat names are display hints in the card's chat order, not scope grants.
pub fn seal_reply(
    session: &PakeSession,
    pairing_id: &str,
    credential: &[u8],
    card: &[u8],
    approved_on: &str,
    chat_names: &[String],
    until: &str,
) -> Result<Vec<u8>, PayloadError> {
    if card.len() > MAX_CARD || chat_names.len() > MAX_CHATS {
        return Err(PayloadError::Limit);
    }
    let envelope = credential::read(credential).map_err(|_| PayloadError::Binding)?;
    if envelope.kind != Kind::Agent
        || envelope.not_after.map(|end| end / DAY) != Some(until_day(until)?)
    {
        return Err(PayloadError::Binding);
    }
    let reply = ReplyJson {
        credential: b64url(credential),
        card: b64url(card),
        approved_on: name(approved_on)?,
        chat_names: chat_names.iter().map(|raw| chat_name(raw)).collect(),
        until: until.to_owned(),
    };
    let json = serde_json::to_vec(&reply).map_err(|_| PayloadError::Format)?;
    let wire_len = 1 + SEAL_OVERHEAD + json.len();
    if wire_len > MAX_REPLY_BYTES {
        return Err(PayloadError::Limit);
    }
    let sealed = session.seal(Seal::Reply, pairing_id, &json)?;
    let mut wire = Vec::with_capacity(wire_len);
    wire.push(VERSION);
    wire.extend_from_slice(&sealed);
    Ok(wire)
}

/// Host-side decoding. The exact signed expiry is authoritative and must
/// agree across the credential and private card, and still be in the future.
pub fn open_reply(
    session: &PakeSession,
    pairing_id: &str,
    wire: &[u8],
    expected_subject: &[u8; 32],
    now: u64,
) -> Result<VerifiedReply, PayloadError> {
    let sealed = frame(wire, MAX_REPLY_BYTES)?;
    let plaintext = session.open(Seal::Reply, pairing_id, sealed)?;
    let reply: ReplyJson = parse_exact(&plaintext)?;
    if reply.chat_names.len() > MAX_CHATS {
        return Err(PayloadError::Limit);
    }
    let credential_bytes = unb64url(&reply.credential).ok_or(PayloadError::Format)?;
    let card_bytes = unb64url(&reply.card).ok_or(PayloadError::Format)?;
    let envelope = credential::verify(&credential_bytes).map_err(|_| PayloadError::Binding)?;
    let card = agent_card::verify(&card_bytes).map_err(|_| PayloadError::Binding)?;
    if envelope.kind != Kind::Agent
        || envelope.subject_key != *expected_subject
        || card.agent_key() != Ok(*expected_subject)
        || card.sponsor_key() != Ok(envelope.identity_key)
        || envelope.not_after != Some(card.expires_at)
        || card.expires_at <= now
        || card.chats.len() != reply.chat_names.len()
        || card.expires_at / DAY != until_day(&reply.until)?
    {
        return Err(PayloadError::Binding);
    }
    Ok(VerifiedReply {
        credential_bytes,
        card_bytes,
        envelope,
        card,
        approved_on: name(&reply.approved_on)?,
        chat_names: reply.chat_names.iter().map(|raw| chat_name(raw)).collect(),
        until: reply.until,
    })
}

fn frame(wire: &[u8], max_bytes: usize) -> Result<&[u8], PayloadError> {
    if wire.len() > max_bytes {
        return Err(PayloadError::Limit);
    }
    wire.strip_prefix(&[VERSION]).ok_or(PayloadError::Format)
}

fn parse_exact<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, PayloadError> {
    if bytes.iter().copied().find(|b| !b.is_ascii_whitespace()) != Some(b'{') {
        return Err(PayloadError::Format);
    }
    let mut stream = serde_json::Deserializer::from_slice(bytes).into_iter::<T>();
    let value = stream
        .next()
        .ok_or(PayloadError::Format)?
        .map_err(|_| PayloadError::Format)?;
    if stream.byte_offset() != bytes.len() {
        return Err(PayloadError::Format);
    }
    Ok(value)
}

fn until_day(until: &str) -> Result<u64, PayloadError> {
    if until.len() != 10 {
        return Err(PayloadError::Format);
    }
    rfc3339(&format!("{until}T00:00:00Z"))
        .map(|midnight| midnight / DAY)
        .ok_or(PayloadError::Format)
}

fn name(raw: &str) -> Result<String, PayloadError> {
    clean_name(raw).ok_or(PayloadError::Format)
}

fn chat_name(raw: &str) -> String {
    let mut clean = clean_name(raw).unwrap_or_default();
    let mut remaining = CHAT_NAME_BYTES;
    for (index, ch) in clean.char_indices() {
        // T1 already removed controls. serde_json only expands quotes and
        // backslashes among the characters left in a clean name.
        let cost = if matches!(ch, '"' | '\\') {
            2
        } else {
            ch.len_utf8()
        };
        if cost > remaining {
            clean.truncate(clean[..index].trim_end().len());
            break;
        }
        remaining -= cost;
    }
    clean
}

#[cfg(test)]
mod tests;
