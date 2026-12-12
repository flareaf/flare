//! Signed agent cards in the encrypted MLS GroupContext, never in a public
//! KeyPackage or leaf (ARCHITECTURE.md §1, §6, §7;
//! docs/guidelines/agents.md A3, A5; docs/guidelines/envelopes.md E4).

use std::collections::BTreeMap;

use openmls::prelude::{Extension, Extensions, GroupContext, UnknownExtension};

use super::{Leaf, MlsError};
use crate::agent_card::{self, AgentCard};
use crate::credential::Kind;

pub(crate) const CONTEXT: u16 = 0xF1A5;
const VERSION: u8 = 1;
// A registry can contain at most one card per member (server MAX_MEMBERS).
const MAX_RECORDS: usize = 1000;
// Both the commit and an accompanying Welcome can carry the registry.
// Leave room for their base64 encoding and the rest of an Add in the
// cell's existing 2 MiB request envelope.
const MAX_BYTES: usize = 512 * 1024;
const FRAME_HEADER_BYTES: usize = 32 + 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Record {
    pub(super) card: AgentCard,
    pub(super) bytes: Vec<u8>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Cards(BTreeMap<[u8; 32], Record>);

impl Cards {
    pub(super) fn read(extensions: &Extensions<GroupContext>) -> Result<Self, MlsError> {
        let mut remaining = registry(extensions)?;

        let mut cards = BTreeMap::new();
        while !remaining.is_empty() {
            if cards.len() == MAX_RECORDS {
                return Err(MlsError::Policy);
            }
            let (subject, bytes, rest) = frame(remaining)?;
            if cards
                .last_key_value()
                .is_some_and(|(last, _)| last >= subject)
            {
                return Err(MlsError::Policy);
            }
            let card = authenticate_subject(subject, bytes)?;
            cards.insert(
                *subject,
                Record {
                    card,
                    bytes: bytes.to_vec(),
                },
            );
            remaining = rest;
        }
        Ok(Self(cards))
    }

    pub(super) fn extension(&self) -> Result<Option<Extension>, MlsError> {
        if self.0.is_empty() {
            return Ok(None);
        }
        let records_bytes = self
            .0
            .values()
            .map(|record| FRAME_HEADER_BYTES + record.bytes.len())
            .sum::<usize>();
        let capacity = 1 + records_bytes;
        if capacity > MAX_BYTES {
            return Err(MlsError::Policy);
        }
        let mut bytes = Vec::with_capacity(capacity);
        bytes.push(VERSION);
        for (subject, record) in &self.0 {
            let len = u16::try_from(record.bytes.len()).map_err(|_| MlsError::Policy)?;
            bytes.extend_from_slice(subject);
            bytes.extend_from_slice(&len.to_be_bytes());
            bytes.extend_from_slice(&record.bytes);
        }
        Ok(Some(Extension::Unknown(CONTEXT, UnknownExtension(bytes))))
    }

    pub(super) fn get(&self, key: &[u8; 32]) -> Option<&Record> {
        self.0.get(key)
    }

    pub(super) fn insert(&mut self, bytes: Vec<u8>) -> Result<(), MlsError> {
        if self.0.len() == MAX_RECORDS {
            return Err(MlsError::Policy);
        }
        let (key, card) = authenticate(&bytes)?;
        let std::collections::btree_map::Entry::Vacant(entry) = self.0.entry(key) else {
            return Err(MlsError::Policy);
        };
        entry.insert(Record { card, bytes });
        Ok(())
    }

    pub(super) fn renew(&mut self, held: &[u8; 32], bytes: Vec<u8>) -> Result<(), MlsError> {
        let (key, card) = authenticate(&bytes)?;
        if &key != held {
            return Err(MlsError::Leaf);
        }
        let record = self.0.get_mut(held).ok_or(MlsError::Leaf)?;
        *record = Record { card, bytes };
        Ok(())
    }

    pub(super) fn remove(&mut self, key: &[u8; 32]) {
        self.0.remove(key);
    }

    pub(super) fn records(&self) -> impl Iterator<Item = (&[u8; 32], &Record)> {
        self.0.iter()
    }
}

/// Find one sender's card in the current accepted epoch. The registry must
/// already have been fully validated at epoch admission: this trusts the
/// authenticated order and skips other subjects' card bodies. It checks
/// framing as it scans and authenticates the exact matching body and subject.
pub(super) fn card_for(
    extensions: &Extensions<GroupContext>,
    subject: &[u8; 32],
) -> Result<Option<AgentCard>, MlsError> {
    card_bytes(extensions, subject)?
        .map(|bytes| authenticate_subject(subject, bytes))
        .transpose()
}

/// Borrow the exact bytes from a context whose registry has been validated.
pub(crate) fn card_bytes<'a>(
    extensions: &'a Extensions<GroupContext>,
    subject: &[u8; 32],
) -> Result<Option<&'a [u8]>, MlsError> {
    let mut remaining = registry(extensions)?;
    for _ in 0..MAX_RECORDS {
        if remaining.is_empty() {
            return Ok(None);
        }
        let (key, bytes, rest) = frame(remaining)?;
        match key.cmp(subject) {
            std::cmp::Ordering::Less => remaining = rest,
            std::cmp::Ordering::Equal => return Ok(Some(bytes)),
            std::cmp::Ordering::Greater => return Ok(None),
        }
    }
    if remaining.is_empty() {
        Ok(None)
    } else {
        Err(MlsError::Policy)
    }
}

/// Verified agent metadata in the room; callers only use this for display.
pub(crate) fn cards_of(
    group: &openmls::prelude::MlsGroup,
) -> Result<impl Iterator<Item = (AgentCard, Vec<u8>)>, MlsError> {
    Ok(Cards::read(group.extensions())?
        .0
        .into_values()
        .map(|record| (record.card, record.bytes)))
}

fn registry(extensions: &Extensions<GroupContext>) -> Result<&[u8], MlsError> {
    let Some(extension) = extensions.unknown(CONTEXT) else {
        return Ok(&[]);
    };
    let bytes = extension.0.as_slice();
    if bytes.len() > MAX_BYTES {
        return Err(MlsError::Policy);
    }
    match bytes.split_first() {
        Some((&VERSION, records)) if !records.is_empty() => Ok(records),
        _ => Err(MlsError::Policy),
    }
}

// Subject, exact signed card, and the bytes after this record.
type Frame<'a> = (&'a [u8; 32], &'a [u8], &'a [u8]);

fn frame(remaining: &[u8]) -> Result<Frame<'_>, MlsError> {
    let (subject, rest) = remaining.split_first_chunk().ok_or(MlsError::Policy)?;
    let (size, rest) = rest.split_first_chunk().ok_or(MlsError::Policy)?;
    let len = usize::from(u16::from_be_bytes(*size));
    if len == 0 || len > agent_card::MAX_CARD {
        return Err(MlsError::Policy);
    }
    let (bytes, rest) = rest.split_at_checked(len).ok_or(MlsError::Policy)?;
    Ok((subject, bytes, rest))
}

fn authenticate_subject(subject: &[u8; 32], bytes: &[u8]) -> Result<AgentCard, MlsError> {
    let (key, card) = authenticate(bytes)?;
    if &key != subject {
        return Err(MlsError::Policy);
    }
    Ok(card)
}

fn authenticate(bytes: &[u8]) -> Result<([u8; 32], AgentCard), MlsError> {
    let card = agent_card::verify(bytes).map_err(|_| MlsError::Policy)?;
    let key = card.agent_key().map_err(|_| MlsError::Policy)?;
    Ok((key, card))
}

/// Bind an authenticated card to its checked credential envelope. Admission
/// supplies a clock; reading an existing epoch may also need expired cards.
pub(super) fn check_bound(leaf: &Leaf, card: &AgentCard, now: Option<u64>) -> Result<(), MlsError> {
    let expires = leaf.not_after.ok_or(MlsError::Leaf)?;
    if leaf.kind != Kind::Agent
        || card.agent_key() != Ok(leaf.subject_key)
        || card.sponsor_key() != Ok(leaf.identity)
        || card.expires_at > expires
        || now.is_some_and(|now| card.expires_at <= now)
    {
        return Err(MlsError::Leaf);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
