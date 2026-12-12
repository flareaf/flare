//! Agent cards carried in the private MLS GroupContext, signed by the
//! sponsor for an exact agent leaf key (ARCHITECTURE.md §6, §7;
//! docs/guidelines/agents.md A3, A5; docs/guidelines/envelopes.md E4;
//! docs/guidelines/text.md T1, T3).

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};

use crate::text::clean_name;

const PREFIX: &[u8; 20] = b"flare agent card v1\0";
const VERSION: u8 = 1;
const HEADER_LEN: usize = 3;
const SIGNATURE_LEN: usize = 64;
pub const MAX_CARD: usize = 2048;
pub const MAX_CHATS: usize = 16;
const MAX_JSON: usize = MAX_CARD - HEADER_LEN - SIGNATURE_LEN;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Read,
    Send,
    React,
    Ask,
    SendFiles,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AiLine {
    pub name: String,
    pub vendor: String,
    /// A URL reported at pairing. A card signature does not establish who owns it.
    pub proven_url: Option<String>,
}

impl AiLine {
    pub fn shown_name(&self) -> Option<String> {
        clean_name(&self.name)
    }

    pub fn shown_vendor(&self) -> Option<String> {
        clean_name(&self.vendor)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentCard {
    pub v: u8,
    pub agent_key: String,
    pub sponsor: String,
    pub label: String,
    pub host: String,
    pub ai: AiLine,
    pub roles: Vec<Role>,
    pub chats: Vec<String>,
    pub expires_at: u64,
}

impl AgentCard {
    pub fn agent_key(&self) -> Result<[u8; 32], CardError> {
        decode_key(&self.agent_key)
    }

    pub fn sponsor_key(&self) -> Result<[u8; 32], CardError> {
        decode_key(&self.sponsor)
    }

    pub fn allows(&self, role: Role) -> bool {
        self.roles.contains(&role)
    }

    /// Plain text for display (T1, T3), never the raw signed label.
    pub fn shown_label(&self) -> String {
        clean_name(&self.label).unwrap_or_else(|| "Agent".into())
    }

    pub fn shown_host(&self) -> Option<String> {
        clean_name(&self.host)
    }

    fn check(&self) -> Result<[u8; 32], CardError> {
        if self.chats.len() > MAX_CHATS {
            return Err(CardError::Length);
        }
        if self.v != VERSION
            || self.expires_at == 0
            || self.roles.is_empty()
            || self
                .roles
                .iter()
                .enumerate()
                .any(|(i, role)| self.roles[..i].contains(role))
        {
            return Err(CardError::Format);
        }
        self.agent_key()?;
        let mut decoded = [0; MAX_JSON];
        for chat in &self.chats {
            if chat.len() > MAX_JSON {
                return Err(CardError::Length);
            }
            // An MLS group id is opaque, not a fixed-width key.
            if !matches!(URL_SAFE_NO_PAD.decode_slice(chat, &mut decoded), Ok(n) if n > 0) {
                return Err(CardError::Format);
            }
        }
        self.sponsor_key()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardError {
    Length,
    Format,
    Signature,
    Key,
}

/// Builds the extension bytes: version, JSON length (BE), JSON, signature.
pub fn sign(sponsor: &SigningKey, card: &AgentCard) -> Result<Vec<u8>, CardError> {
    if card.check()? != *sponsor.verifying_key().as_bytes() {
        return Err(CardError::Key);
    }
    let mut signed = signing_buffer();
    let mut remaining = &mut signed[PREFIX.len()..];
    serde_json::to_writer(&mut remaining, card).map_err(|err| {
        if err.is_io() {
            CardError::Length
        } else {
            CardError::Format
        }
    })?;
    let len = MAX_JSON - remaining.len();
    let json_len = u16::try_from(len).map_err(|_| CardError::Length)?;
    let signature = sponsor.sign(&signed[..PREFIX.len() + len]);
    let mut wire = Vec::with_capacity(HEADER_LEN + len + SIGNATURE_LEN);
    wire.push(VERSION);
    wire.extend_from_slice(&json_len.to_be_bytes());
    wire.extend_from_slice(&signed[PREFIX.len()..PREFIX.len() + len]);
    wire.extend_from_slice(&signature.to_bytes());
    Ok(wire)
}

/// Checks the exact signed JSON against the named sponsor. The MLS caller
/// must bind sponsor, agent key and expiry to a checked leaf and credential.
pub fn verify(bytes: &[u8]) -> Result<AgentCard, CardError> {
    if !(HEADER_LEN + SIGNATURE_LEN..=MAX_CARD).contains(&bytes.len()) {
        return Err(CardError::Length);
    }
    if bytes[0] != VERSION {
        return Err(CardError::Format);
    }
    let len = usize::from(u16::from_be_bytes([bytes[1], bytes[2]]));
    if bytes.len() != HEADER_LEN + len + SIGNATURE_LEN {
        return Err(CardError::Length);
    }
    let (json, signature) = bytes[HEADER_LEN..].split_at(len);
    let card: AgentCard = serde_json::from_slice(json).map_err(|_| CardError::Format)?;
    let sponsor = VerifyingKey::from_bytes(&card.check()?).map_err(|_| CardError::Key)?;
    let signature = Signature::from_slice(signature).map_err(|_| CardError::Signature)?;
    let mut signed = signing_buffer();
    let signed = &mut signed[..PREFIX.len() + len];
    signed[PREFIX.len()..].copy_from_slice(json);
    sponsor
        .verify_strict(signed, &signature)
        .map_err(|_| CardError::Signature)?;
    Ok(card)
}

fn decode_key(text: &str) -> Result<[u8; 32], CardError> {
    let mut key = [0; 32];
    // URL_SAFE_NO_PAD rejects padding and nonzero unused bits.
    match URL_SAFE_NO_PAD.decode_slice(text, &mut key) {
        Ok(32) => Ok(key),
        _ => Err(CardError::Key),
    }
}

fn signing_buffer() -> [u8; PREFIX.len() + MAX_JSON] {
    let mut signed = [0; PREFIX.len() + MAX_JSON];
    signed[..PREFIX.len()].copy_from_slice(PREFIX);
    signed
}

#[cfg(test)]
mod tests;
