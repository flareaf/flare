//! Configure MLS from either a local device key or a sponsor-issued agent
//! envelope. Agent cards remain private to MLS group state (ARCHITECTURE.md
//! §6, §7; docs/guidelines/envelopes.md E4; docs/guidelines/agents.md A3, A5).

use std::collections::HashMap;

use ed25519_dalek::SigningKey;
use openmls::prelude::*;
use openmls_basic_credential::SignatureKeyPair;
use openmls_libcrux_crypto::Provider;
use openmls_traits::OpenMlsProvider;

use super::{Change, Mls, MlsError, admitted_leaf, agent_admission, agent_cards, check_leaf_at};
use crate::agent_card::{self, AgentCard};
use crate::clock::unix_seconds;
use crate::credential::{self, Kind};

impl Mls {
    /// A person's MLS state from the local identity and device keys.
    pub fn new(
        identity: &SigningKey,
        device: &SigningKey,
        rows: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<Self, MlsError> {
        let envelope = credential::build(identity, &device.verifying_key(), Kind::Device, None);
        Self::from_credential(
            device,
            BasicCredential::new(envelope).into(),
            identity.verifying_key().to_bytes(),
            false,
            rows,
        )
    }

    /// Establish an agent signer without ever receiving its sponsor's private
    /// key. Check the private card here, but only the credential is public.
    pub fn for_agent(
        device: &SigningKey,
        envelope: Vec<u8>,
        card: &[u8],
        rows: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<Self, MlsError> {
        Self::agent_from_store(device, envelope, card, rows, Some(unix_seconds()))
    }

    /// A restored host may receive its sponsor's renewal after expiry.
    pub(crate) fn restore_agent(
        device: &SigningKey,
        envelope: Vec<u8>,
        card: &[u8],
        rows: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<Self, MlsError> {
        Self::agent_from_store(device, envelope, card, rows, None)
    }

    fn agent_from_store(
        device: &SigningKey,
        envelope: Vec<u8>,
        card: &[u8],
        rows: Vec<(Vec<u8>, Vec<u8>)>,
        now: Option<u64>,
    ) -> Result<Self, MlsError> {
        let subject = device.verifying_key().to_bytes();
        let leaf = verify_agent(&envelope, &subject)?;
        let card = verified_card(card)?;
        if now.is_some() && leaf.not_after != Some(card.expires_at) {
            return Err(MlsError::Leaf);
        }
        agent_cards::check_bound(&leaf, &card, now)?;
        Self::from_credential(
            device,
            BasicCredential::new(envelope).into(),
            leaf.identity,
            true,
            rows,
        )
    }

    pub(crate) fn check_agent_renewal(
        &self,
        envelope: &[u8],
        card: &[u8],
        previous_card: &[u8],
    ) -> Result<(), MlsError> {
        let subject = self.credential.signature_key.as_slice();
        let old = admitted_leaf(&self.credential.credential, subject)?;
        let new = verify_agent(envelope, &old.subject_key)?;
        agent_admission::check_replacement(
            &old,
            &verified_card(previous_card)?,
            &new,
            &verified_card(card)?,
            unix_seconds(),
        )
    }

    /// Adopt only the envelope already checked and durably stored with its card.
    pub(crate) fn install_agent_credential(&mut self, envelope: Vec<u8>) {
        self.credential.credential = BasicCredential::new(envelope).into();
    }

    /// Each group may still hold a different, older credential for this host.
    pub(crate) fn agent_renewal_change(
        &self,
        group: &MlsGroup,
        card: &[u8],
    ) -> Result<Option<Change>, MlsError> {
        if !self.agent {
            return Err(MlsError::Leaf);
        }
        let node = group.own_leaf_node().ok_or(MlsError::Leaf)?;
        let subject = self.credential.signature_key.as_slice();
        let old = admitted_leaf(node.credential(), subject)?;
        let held =
            agent_cards::card_bytes(group.extensions(), &old.subject_key)?.ok_or(MlsError::Leaf)?;
        if node.credential() == &self.credential.credential && held == card {
            return Ok(None);
        }
        let now = unix_seconds();
        let new = check_leaf_at(&self.credential.credential, subject, now)?;
        agent_admission::check_replacement(
            &old,
            &verified_card(held)?,
            &new,
            &verified_card(card)?,
            now,
        )?;
        Ok(Some(Change {
            agent_cards: vec![card.to_vec()],
            renewal: Some(
                LeafNodeParameters::builder()
                    .with_credential_with_key(self.credential.clone())
                    .build(),
            ),
            ..Default::default()
        }))
    }

    fn from_credential(
        device: &SigningKey,
        credential: Credential,
        identity: [u8; 32],
        agent: bool,
        rows: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<Self, MlsError> {
        let provider = Provider::new().map_err(|_| MlsError::Library)?;
        let stored: HashMap<_, _> = rows.into_iter().collect();
        provider
            .storage()
            .values
            .write()
            .map_err(|_| MlsError::Library)?
            .clone_from(&stored);
        let public = device.verifying_key().to_bytes();
        let signer = SignatureKeyPair::from_raw(
            SignatureScheme::ED25519,
            device.to_bytes().to_vec(),
            public.to_vec(),
        );
        Ok(Self {
            provider,
            signer,
            credential: CredentialWithKey {
                credential,
                signature_key: public.to_vec().into(),
            },
            identity,
            agent,
            stored,
        })
    }
}

fn verify_agent(envelope: &[u8], subject: &[u8; 32]) -> Result<super::Leaf, MlsError> {
    let envelope = credential::verify(envelope).map_err(|_| MlsError::Leaf)?;
    if envelope.kind != Kind::Agent || &envelope.subject_key != subject {
        return Err(MlsError::Leaf);
    }
    Ok(envelope.into())
}

fn verified_card(bytes: &[u8]) -> Result<AgentCard, MlsError> {
    agent_card::verify(bytes).map_err(|_| MlsError::Leaf)
}
