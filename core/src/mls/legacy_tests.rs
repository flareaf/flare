//! Pre-F1 MLS fixtures and transition cases (docs/guidelines/envelopes.md E1, E4;
//! docs/guidelines/delivery.md D9).

#![allow(clippy::unwrap_used)]

use ed25519_dalek::SigningKey;
use openmls::prelude::tls_codec::{Deserialize as _, Serialize as _};
use openmls_traits::OpenMlsProvider;

use super::*;
use crate::codec::sha256;
use crate::mls::commit::Commit;
use crate::mls::{
    Change, GroupState, Mls, PADDING, PAST_EPOCHS, Processed, SUITE, admitted_refs, check_leaf,
};

// The exact algorithms and capabilities advertised before F1, not today's
// KeyPackage or leaf capabilities in an otherwise empty context.
fn old_capabilities() -> Capabilities {
    Capabilities::new(
        None,
        Some(&[SUITE]),
        None,
        None,
        Some(&[CredentialType::Basic]),
    )
}

impl Mls {
    pub(crate) fn test_create_legacy(&self) -> Result<MlsGroup, MlsError> {
        let config = MlsGroupCreateConfig::builder()
            .ciphersuite(SUITE)
            .capabilities(old_capabilities())
            .wire_format_policy(PURE_CIPHERTEXT_WIRE_FORMAT_POLICY)
            .use_ratchet_tree_extension(true)
            .padding_size(PADDING)
            .max_past_epochs(PAST_EPOCHS)
            .build();
        MlsGroup::new(
            self.provider(),
            &self.signer,
            &config,
            self.credential.clone(),
        )
        .map_err(|_| MlsError::Library)
    }

    pub(crate) fn test_legacy_key_package(&self) -> Result<(Vec<u8>, Vec<u8>), MlsError> {
        let bundle = KeyPackage::builder()
            .leaf_node_capabilities(old_capabilities())
            .build(
                SUITE,
                self.provider(),
                &self.signer,
                self.credential.clone(),
            )
            .map_err(|_| MlsError::Library)?;
        let package = bundle.key_package();
        let bytes = package
            .tls_serialize_detached()
            .map_err(|_| MlsError::Library)?;
        let reference = package
            .hash_ref(self.provider().crypto())
            .map_err(|_| MlsError::Library)?
            .tls_serialize_detached()
            .map_err(|_| MlsError::Library)?;
        Ok((bytes, reference))
    }

    pub(crate) fn test_claim_legacy(
        &self,
        bytes: &[u8],
        identity: &[u8; 32],
    ) -> Result<KeyPackage, MlsError> {
        let package = self.package(bytes)?;
        let leaf = package.leaf_node();
        let owner = check_leaf(leaf.credential(), leaf.signature_key().as_slice())?;
        if &owner.identity != identity || owner.kind != Kind::Device {
            return Err(MlsError::Leaf);
        }
        Ok(package)
    }

    pub(crate) fn test_add_legacy(
        &self,
        group: &mut MlsGroup,
        package: KeyPackage,
    ) -> Result<Commit, MlsError> {
        let (commit, welcome, _) = group
            .add_members(self.provider(), &self.signer, &[package])
            .map_err(|_| MlsError::Library)?;
        Ok(Commit {
            commit: commit
                .tls_serialize_detached()
                .map_err(|_| MlsError::Library)?,
            welcome: Some(
                welcome
                    .tls_serialize_detached()
                    .map_err(|_| MlsError::Library)?,
            ),
            removed_refs: Vec::new(),
        })
    }
}

struct Pair {
    host: Mls,
    host_group: MlsGroup,
    guest: Mls,
    guest_group: MlsGroup,
    refs: LeafRefs,
}

fn device(identity: u8, subject: u8) -> Mls {
    Mls::new(
        &SigningKey::from_bytes(&[identity; 32]),
        &SigningKey::from_bytes(&[subject; 32]),
        Vec::new(),
    )
    .unwrap()
}

fn pair() -> Pair {
    let host = device(1, 2);
    let guest = device(3, 4);
    let mut host_group = host.test_create_legacy().unwrap();
    let (bytes, _) = guest.test_legacy_key_package().unwrap();
    assert!(!host.current(&bytes));
    let package = host.test_claim_legacy(&bytes, &guest.identity).unwrap();
    let first = host.test_add_legacy(&mut host_group, package).unwrap();
    host.merge(&mut host_group).unwrap();
    let (guest_group, people, state) = guest.join(&first.welcome.unwrap(), None).unwrap();
    assert_eq!(people, [host.identity]);
    assert!(state.is_none());
    let refs = LeafRefs(
        [(&host, "existing-a@cell"), (&guest, "existing-b@cell")]
            .into_iter()
            .map(|(mls, reference)| {
                (
                    b64url(mls.credential.signature_key.as_slice()),
                    reference.into(),
                )
            })
            .collect(),
    );
    Pair {
        host,
        host_group,
        guest,
        guest_group,
        refs,
    }
}

fn refresh(sender: &Mls, origin: &mut MlsGroup, peer: &Mls, remote: &mut MlsGroup) {
    let update = sender.commit(origin, &Change::default()).unwrap();
    sender.merge(origin).unwrap();
    assert!(matches!(
        peer.process(remote, &update.commit),
        Ok(Processed::Commit {
            welcomed: false,
            evidence,
            ..
        }) if evidence.added.is_empty() && evidence.removed.is_empty()
    ));
}

impl Pair {
    fn finish_refresh(&mut self) {
        refresh(
            &self.host,
            &mut self.host_group,
            &self.guest,
            &mut self.guest_group,
        );
        refresh(
            &self.guest,
            &mut self.guest_group,
            &self.host,
            &mut self.host_group,
        );
    }
}

#[test]
fn genuine_legacy_peers_refresh_then_agree_on_an_in_place_refs_only_commit() {
    let mut pair = pair();
    for group in [&pair.host_group, &pair.guest_group] {
        assert_eq!(is_legacy(group), Ok(true));
        assert!(legacy_needs_update(group));
        assert!(!legacy_ready(group));
    }
    let id = pair.host_group.group_id().clone();
    assert!(matches!(
        pair.host
            .commit_legacy_refs(&mut pair.host_group, &pair.refs),
        Err(MlsError::Policy)
    ));
    refresh(
        &pair.host,
        &mut pair.host_group,
        &pair.guest,
        &mut pair.guest_group,
    );
    assert!(!legacy_needs_update(&pair.host_group));
    assert!(legacy_needs_update(&pair.guest_group));
    assert!(!legacy_ready(&pair.host_group));
    assert!(matches!(
        pair.host
            .commit_legacy_refs(&mut pair.host_group, &pair.refs),
        Err(MlsError::Policy)
    ));
    refresh(
        &pair.guest,
        &mut pair.guest_group,
        &pair.host,
        &mut pair.host_group,
    );
    for group in [&pair.host_group, &pair.guest_group] {
        assert_eq!(is_legacy(group), Ok(true));
        assert!(legacy_ready(group));
        assert!(!legacy_needs_update(group));
    }
    let previous = pair.host.token(&pair.host_group).unwrap();
    let pending = pair
        .host
        .commit_legacy_refs(&mut pair.host_group, &pair.refs)
        .unwrap();
    assert!(matches!(
        MlsMessageIn::tls_deserialize_exact(&pending.commit)
            .unwrap()
            .extract(),
        MlsMessageBodyIn::PrivateMessage(_)
    ));
    assert!(pending.welcome.is_none());
    assert!(pending.removed_refs.is_empty());
    pair.host.merge(&mut pair.host_group).unwrap();
    assert!(matches!(
        pair.guest
            .process_refs(&mut pair.guest_group, &pending.commit, Some(&pair.refs)),
        Ok(Processed::Commit {
            welcomed: false,
            ..
        })
    ));
    assert_eq!(pair.host_group.group_id(), &id);
    assert_eq!(pair.guest_group.group_id(), &id);
    assert_eq!(pair.host_group.epoch(), pair.guest_group.epoch());
    let next = pair.host.token(&pair.host_group).unwrap();
    assert_ne!(next, previous);
    assert_eq!(next, pair.guest.token(&pair.guest_group).unwrap());
    for group in [&pair.host_group, &pair.guest_group] {
        assert_eq!(is_legacy(group), Ok(false));
        assert_eq!(admitted_refs(group).unwrap(), pair.refs);
        assert!(ext::group_state(group).is_none());
    }
    assert!(matches!(
        pair.host
            .commit_legacy_refs(&mut pair.host_group, &pair.refs),
        Err(MlsError::Policy)
    ));
}

#[test]
fn a_legacy_refs_commit_needs_both_exact_leaf_keys_and_distinct_references() {
    let mut pair = pair();
    pair.finish_refresh();
    let mut missing = pair.refs.clone();
    let (key, reference) = missing.0.pop_last().unwrap();
    let mut outsider = missing.clone();
    outsider.0.insert(b64url(&[9; 32]), reference.clone());
    let mut extra = pair.refs.clone();
    extra.0.insert(b64url(&[9; 32]), "extra@cell".into());
    let mut duplicate = pair.refs.clone();
    duplicate
        .0
        .insert(key, missing.0.values().next().unwrap().clone());
    for refs in [&missing, &outsider, &extra, &duplicate] {
        assert!(matches!(
            pair.host.commit_legacy_refs(&mut pair.host_group, refs),
            Err(MlsError::Policy)
        ));
        assert!(pair.host_group.pending_commit().is_none());
    }
}

#[test]
fn a_legacy_receiver_rejects_unconfirmed_or_different_delivery_references() {
    for known in [false, true] {
        let mut pair = pair();
        pair.finish_refresh();
        let mut forged = pair.refs.clone();
        *forged.0.values_mut().next().unwrap() = "different@cell".into();
        let pending = pair
            .host
            .commit_legacy_refs(&mut pair.host_group, &forged)
            .unwrap();
        let original = pair.guest_group.epoch();
        let expected = known.then_some(&pair.refs);
        assert!(matches!(
            pair.guest
                .process_refs(&mut pair.guest_group, &pending.commit, expected),
            Err(MlsError::Policy)
        ));
        assert_eq!(pair.guest_group.epoch(), original);
        assert_eq!(is_legacy(&pair.guest_group), Ok(true));
    }
}

#[test]
fn a_legacy_receiver_refuses_a_combined_bootstrap_and_add_or_group_settings() {
    for add in [true, false] {
        let mut pair = pair();
        pair.finish_refresh();
        let provider = pair.host.provider();
        let outsider = device(5, 6);
        let mut refs = pair.refs.clone();
        let adds = if add {
            let (bytes, _) = outsider.key_package(false).unwrap();
            refs.0.insert(
                b64url(outsider.credential.signature_key.as_slice()),
                format!("{}@cell", b64url(&sha256(&bytes))),
            );
            vec![
                pair.host
                    .claimed_person_package(&bytes, &outsider.identity)
                    .unwrap(),
            ]
        } else {
            Vec::new()
        };
        let state = (!add).then(|| GroupState::new("veto", &pair.host.identity, 2));
        let raw = pair
            .host_group
            .commit_builder()
            .consume_proposal_store(false)
            .propose_adds(adds)
            .propose_group_context_extensions(ext::extensions(state.as_ref(), &refs).unwrap())
            .unwrap()
            .load_psks(provider.storage())
            .unwrap()
            .build(
                provider.rand(),
                provider.crypto(),
                &pair.host.signer,
                |_| true,
            )
            .unwrap()
            .stage_commit(provider)
            .unwrap()
            .into_messages()
            .0
            .tls_serialize_detached()
            .unwrap();
        assert!(matches!(
            pair.guest
                .process_refs(&mut pair.guest_group, &raw, Some(&refs)),
            Err(MlsError::Policy)
        ));
        assert_eq!(is_legacy(&pair.guest_group), Ok(true));
    }
}

#[test]
fn a_legacy_refs_commit_refuses_two_devices_of_only_one_account() {
    let host = device(1, 2);
    let same_account = device(1, 4);
    let mut group = MlsGroup::new(
        host.provider(),
        &host.signer,
        &crate::mls::create_config(Extensions::empty()),
        host.credential.clone(),
    )
    .unwrap();
    let (bytes, _) = same_account.key_package(false).unwrap();
    let package = host
        .claimed_person_package(&bytes, &same_account.identity)
        .unwrap();
    host.test_add_legacy(&mut group, package).unwrap();
    host.merge(&mut group).unwrap();
    let refs = LeafRefs(
        group
            .members()
            .zip(["existing-a@cell", "existing-b@cell"])
            .map(|(member, reference)| (b64url(&member.signature_key), reference.into()))
            .collect(),
    );
    assert_eq!(is_legacy(&group), Ok(true));
    assert!(legacy_ready(&group));
    assert!(matches!(
        host.commit_legacy_refs(&mut group, &refs),
        Err(MlsError::Policy)
    ));
}
