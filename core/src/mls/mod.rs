//! MLS for one device: its signer, its leaf credential and its groups, on
//! the X-Wing suite, with OpenMLS's state kept in the encrypted store
//! (ARCHITECTURE.md D1, D2; docs/guidelines/envelopes.md E1, E4;
//! docs/guidelines/keys.md K2, K11, K12; roadmap decisions 21–23; the ring 1
//! brief in tmp/flare-backend/roadmap/index.md, from
//! spikes/mls-roundtrip/FINDINGS.md).
//!
//! OpenMLS writes its state into an in-memory map. After each operation the
//! map is compared with what the store last held, and the difference is
//! written in the same transaction as whatever the operation produced.

mod agent_admission;
mod agent_cards;
#[cfg(test)]
mod agent_tests;
mod commit;
mod commit_leaves;
mod device_credential;
mod ext;
mod group;
mod hpke_keys;
mod leave;
mod legacy;
mod policy;
pub(crate) mod quiet;
mod scoped_agents;
#[cfg(test)]
mod tests;
pub(crate) mod tree_blob;
use std::collections::HashMap;

pub(crate) use agent_cards::{CONTEXT as AGENT_CARDS_CONTEXT, card_bytes, cards_of};
pub(crate) use commit::{Change, Commit};
pub use commit_leaves::CommitLeaves;
pub use ext::{AgentPolicy, Who};
pub(crate) use ext::{
    EngagementState, GroupState, LeafRefs, OPEN_GROUP_MAX, admitted_refs, group_state,
    may_post_with,
};
pub use group::{EngagementRoom, Processed, is_external_commit};
pub(crate) use leave::{leaves_of, lowest_other_leaf, voluntary};
pub(crate) use legacy::{is_legacy, legacy_needs_update, legacy_ready};
use openmls::prelude::tls_codec::{Deserialize as _, Serialize as _};
use openmls::prelude::*;
use openmls_basic_credential::SignatureKeyPair;
use openmls_libcrux_crypto::Provider;
use openmls_traits::OpenMlsProvider;
use openmls_traits::storage::StorageProvider as _;
pub(crate) use policy::self_removals;
pub(crate) use scoped_agents::{AgentProposal, may_remove_agent, supports_agents};
pub(crate) use tree_blob::TreeBlob;

use crate::credential::{self, Kind};

/// ARCHITECTURE.md D2: X25519 with ML-KEM-768, ChaCha20-Poly1305, Ed25519.
pub const SUITE: Ciphersuite = Ciphersuite::MLS_256_XWING_CHACHA20POLY1305_SHA256_Ed25519;
/// The exporter label of a group's delivery token (contracts/delivery_token.json).
pub const TOKEN_LABEL: &str = "flare delivery token";
const PADDING: usize = 256; // Decision 22.
/// A message sent just before a commit the reader already merged still
/// decrypts: the reader keeps a few past epochs' secrets.
pub(crate) const PAST_EPOCHS: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MlsError {
    /// OpenMLS refused or failed.
    Library,
    /// A leaf whose credential the identity key did not sign for that
    /// leaf's key, or not for the account the cell named (K2).
    Leaf,
    /// Bytes that are not the MLS message expected.
    Message,
    /// A package from before authenticated group state.
    Outdated,
    /// The group's current policy refused the change.
    Policy,
}

/// The rows to write so the store holds what OpenMLS holds.
#[derive(Default)]
pub struct Changes {
    pub upserts: Vec<(Vec<u8>, Vec<u8>)>,
    pub deletes: Vec<Vec<u8>>,
}

pub struct Mls {
    provider: Provider,
    signer: SignatureKeyPair,
    credential: CredentialWithKey,
    identity: [u8; 32],
    agent: bool,
    /// What the store holds.
    stored: HashMap<Vec<u8>, Vec<u8>>,
}

impl Mls {
    pub fn storage(&self) -> &openmls_memory_storage::MemoryStorage {
        self.provider.storage()
    }

    /// The device's credential envelope (contracts/credential.json).
    pub fn envelope(&self) -> Result<Vec<u8>, MlsError> {
        let basic = BasicCredential::try_from(self.credential.credential.clone())
            .map_err(|_| MlsError::Library)?;
        Ok(basic.identity().to_vec())
    }

    /// What changed since the store last caught up.
    pub fn changes(&self) -> Result<Changes, MlsError> {
        let values = self
            .provider
            .storage()
            .values
            .read()
            .map_err(|_| MlsError::Library)?;
        let mut changes = Changes::default();
        for (key, value) in values.iter() {
            if self.stored.get(key) != Some(value) {
                changes.upserts.push((key.clone(), value.clone()));
            }
        }
        for key in self.stored.keys() {
            if !values.contains_key(key) {
                changes.deletes.push(key.clone());
            }
        }
        Ok(changes)
    }

    /// The store committed `changes`.
    pub fn stored(&mut self, changes: Changes) {
        for key in changes.deletes {
            self.stored.remove(&key);
        }
        self.stored.extend(changes.upserts);
    }

    /// The store did not commit: OpenMLS goes back to what it holds.
    pub fn rollback(&self) -> Result<(), MlsError> {
        self.provider
            .storage()
            .values
            .write()
            .map_err(|_| MlsError::Library)?
            .clone_from(&self.stored);
        Ok(())
    }

    /// A new key package: its bytes and MLS's own reference to it. A last
    /// resort keeps its private key for reuse (K12).
    pub fn key_package(&self, last_resort: bool) -> Result<(Vec<u8>, Vec<u8>), MlsError> {
        let mut builder = KeyPackage::builder().leaf_node_capabilities(capabilities());
        if last_resort {
            builder = builder.mark_as_last_resort();
        }
        let bundle = builder
            .build(SUITE, &self.provider, &self.signer, self.credential.clone())
            .map_err(|_| MlsError::Library)?;
        let package = bundle.key_package();
        let bytes = package
            .tls_serialize_detached()
            .map_err(|_| MlsError::Library)?;
        let reference = package
            .hash_ref(self.provider.crypto())
            .map_err(|_| MlsError::Library)?
            .tls_serialize_detached()
            .map_err(|_| MlsError::Library)?;
        Ok((bytes, reference))
    }

    /// Whether the private half of a key package is still held: a Welcome
    /// that used an ordinary package deletes it.
    pub fn holds_key_package(&self, mls_ref: &[u8]) -> bool {
        let Ok(reference) = KeyPackageRef::tls_deserialize_exact(mls_ref) else {
            return false;
        };
        matches!(
            self.provider
                .storage()
                .key_package::<KeyPackageRef, KeyPackageBundle>(&reference),
            Ok(Some(_))
        )
    }

    #[cfg(test)]
    pub(crate) fn claimed_key_package(
        &self,
        bytes: &[u8],
        identity: &[u8; 32],
    ) -> Result<KeyPackage, MlsError> {
        self.claimed_package(bytes, identity, None)
    }

    fn claimed_package(
        &self,
        bytes: &[u8],
        identity: &[u8; 32],
        kind: Option<Kind>,
    ) -> Result<KeyPackage, MlsError> {
        let package = self.package(bytes)?;
        let leaf = package.leaf_node();
        scoped_agents::public_package(&package)?;
        let owner = check_leaf(leaf.credential(), leaf.signature_key().as_slice())?;
        if &owner.identity != identity || kind.is_some_and(|kind| owner.kind != kind) {
            return Err(MlsError::Leaf);
        }
        if !legacy::supports_context(package.leaf_node().capabilities()) {
            return Err(MlsError::Outdated);
        }
        Ok(package)
    }

    /// A person claim cannot use an agent leaf bearing the sponsor identity.
    pub(crate) fn claimed_person_package(
        &self,
        bytes: &[u8],
        identity: &[u8; 32],
    ) -> Result<KeyPackage, MlsError> {
        self.claimed_package(bytes, identity, Some(Kind::Device))
    }

    /// Claim one exact agent and its separately authenticated private card.
    /// The public bytes never supply permission, scope, or display details.
    pub fn claimed_agent_package(
        &self,
        bytes: &[u8],
        sponsor: &[u8; 32],
        subject: &[u8; 32],
        card: &[u8],
    ) -> Result<KeyPackage, MlsError> {
        let package = self.claimed_package(bytes, sponsor, Some(Kind::Agent))?;
        let node = package.leaf_node();
        let leaf = admitted_leaf(node.credential(), node.signature_key().as_slice())?;
        if &leaf.subject_key != subject {
            return Err(MlsError::Leaf);
        }
        if !supports_agents(node) {
            return Err(MlsError::Outdated);
        }
        let card = crate::agent_card::verify(card).map_err(|_| MlsError::Leaf)?;
        agent_cards::check_bound(&leaf, &card, Some(crate::clock::unix_seconds()))?;
        Ok(package)
    }

    /// Check a locally generated last-resort package against today's capabilities.
    pub fn current(&self, bytes: &[u8]) -> bool {
        self.package(bytes)
            .is_ok_and(|package| legacy::supports_context(package.leaf_node().capabilities()))
    }

    fn package(&self, bytes: &[u8]) -> Result<KeyPackage, MlsError> {
        let package = KeyPackageIn::tls_deserialize_exact(bytes)
            .map_err(|_| MlsError::Message)?
            .validate(self.provider.crypto(), ProtocolVersion::Mls10)
            .map_err(|_| MlsError::Message)?;
        if package.ciphersuite() != SUITE {
            return Err(MlsError::Message);
        }
        Ok(package)
    }

    fn provider(&self) -> &Provider {
        &self.provider
    }
}

/// The leaf capabilities, named: OpenMLS's default lists X-Wing only with a
/// feature that cannot be turned on beside rusqlite (FINDINGS.md, 5).
fn capabilities() -> Capabilities {
    Capabilities::new(
        None,
        Some(&[SUITE]),
        Some(&[
            ExtensionType::LastResort,
            ExtensionType::Unknown(ext::GROUP_STATE),
            ExtensionType::Unknown(ext::LEAF_REFS),
            ExtensionType::Unknown(agent_cards::CONTEXT),
            ExtensionType::Unknown(ext::TREE_BLOB),
            quiet::KIND,
        ]),
        None,
        Some(&[CredentialType::Basic]),
    )
}

fn create_config(extensions: Extensions<GroupContext>) -> MlsGroupCreateConfig {
    MlsGroupCreateConfig::builder()
        .ciphersuite(SUITE)
        .capabilities(capabilities())
        .with_group_context_extensions(extensions)
        .wire_format_policy(PURE_CIPHERTEXT_WIRE_FORMAT_POLICY)
        .use_ratchet_tree_extension(true)
        .padding_size(PADDING)
        .max_past_epochs(PAST_EPOCHS)
        .build()
}

fn join_config() -> MlsGroupJoinConfig {
    MlsGroupJoinConfig::builder()
        .wire_format_policy(PURE_CIPHERTEXT_WIRE_FORMAT_POLICY)
        .use_ratchet_tree_extension(true)
        .padding_size(PADDING)
        .max_past_epochs(PAST_EPOCHS)
        .build()
}

/// Who a leaf speaks for (K2, E4, A3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Leaf {
    pub identity: [u8; 32],
    pub subject_key: [u8; 32],
    pub kind: Kind,
    pub not_after: Option<u64>,
}

pub fn check_leaf(credential: &Credential, signature_key: &[u8]) -> Result<Leaf, MlsError> {
    check_leaf_at(credential, signature_key, crate::clock::unix_seconds())
}

fn check_leaf_at(
    credential: &Credential,
    signature_key: &[u8],
    now: u64,
) -> Result<Leaf, MlsError> {
    let envelope = read_envelope(credential, true)?;
    if envelope.not_after.is_some_and(|end| end <= now) {
        return Err(MlsError::Leaf);
    }
    leaf(envelope, signature_key)
}

fn leaf(envelope: credential::Envelope, signature_key: &[u8]) -> Result<Leaf, MlsError> {
    if envelope.subject_key.as_slice() != signature_key {
        return Err(MlsError::Leaf);
    }
    Ok(envelope.into())
}

impl From<credential::Envelope> for Leaf {
    fn from(envelope: credential::Envelope) -> Self {
        Self {
            identity: envelope.identity_key,
            subject_key: envelope.subject_key,
            kind: envelope.kind,
            not_after: envelope.not_after,
        }
    }
}

/// Only for a leaf in a joined/merged (already checked) tree, or immediately
/// after the credential's signature was checked on a staged leaf.
pub(crate) fn admitted_leaf(
    credential: &Credential,
    signature_key: &[u8],
) -> Result<Leaf, MlsError> {
    let envelope = read_envelope(credential, false)?;
    leaf(envelope, signature_key)
}

fn read_envelope(credential: &Credential, verify: bool) -> Result<credential::Envelope, MlsError> {
    if credential.credential_type() != CredentialType::Basic {
        return Err(MlsError::Leaf);
    }
    let bytes = credential.serialized_content();
    if verify {
        credential::verify(bytes)
    } else {
        credential::read(bytes)
    }
    .map_err(|_| MlsError::Leaf)
}

/// OpenMLS matches both the credential and signature key against the
/// original epoch. Never look up an old sender by a current tree index.
fn application_sender(credential: &Credential, now: u64, own: bool) -> Result<Leaf, MlsError> {
    let envelope = read_envelope(credential, own)?;
    if envelope.not_after.is_some_and(|end| end <= now) {
        return Err(MlsError::Leaf);
    }
    Ok(envelope.into())
}

pub(crate) fn member_key(leaf: &Leaf) -> [u8; 32] {
    match leaf.kind {
        Kind::Device => leaf.identity,
        Kind::Agent => leaf.subject_key,
    }
}

pub(crate) fn members(
    group: &MlsGroup,
) -> impl Iterator<Item = Result<(LeafNodeIndex, Leaf), MlsError>> + '_ {
    group.members().map(|member| {
        Ok((
            member.index,
            admitted_leaf(&member.credential, &member.signature_key)?,
        ))
    })
}
