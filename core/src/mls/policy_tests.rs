//! Staged MLS policy cases (docs/guidelines/envelopes.md E1, E4;
//! wireframes 11.2 and 11.6; roadmap task 10).

#![allow(clippy::unwrap_used)]

use ed25519_dalek::SigningKey;
use openmls::prelude::tls_codec::Serialize as _;

use super::*;
use crate::mls::ext::{group_state, leaf_refs};
use crate::mls::{Change, Mls};

struct Pair {
    host: Mls,
    host_group: MlsGroup,
    guest: Mls,
    guest_group: MlsGroup,
}

fn device(identity: u8, device: u8) -> Mls {
    Mls::new(
        &SigningKey::from_bytes(&[identity; 32]),
        &SigningKey::from_bytes(&[device; 32]),
        Vec::new(),
    )
    .unwrap()
}

fn claim(claimer: &Mls, entrant: &Mls) -> (KeyPackage, String) {
    let (bytes, _) = entrant.key_package(false).unwrap();
    (
        claimer
            .claimed_person_package(&bytes, &entrant.identity)
            .unwrap(),
        crate::tokens::key_package_ref(&bytes, "cell"),
    )
}

fn pair(size: usize) -> Pair {
    let host = device(1, 2);
    let guest = device(3, 4);
    let state = GroupState::new("Group", &host.identity, size);
    let mut host_group = host.create_group(Some(&state), "host@cell").unwrap();
    let commit = host
        .commit(
            &mut host_group,
            &Change {
                adds: vec![claim(&host, &guest)],
                ..Change::default()
            },
        )
        .unwrap();
    host.merge(&mut host_group).unwrap();
    let guest_group = guest.join(&commit.welcome.unwrap(), None).unwrap().0;
    Pair {
        host,
        host_group,
        guest,
        guest_group,
    }
}

fn raw_commit(
    mls: &Mls,
    group: &mut MlsGroup,
    adds: Vec<KeyPackage>,
    context: Option<Extensions<GroupContext>>,
) -> Vec<u8> {
    let builder = group
        .commit_builder()
        .consume_proposal_store(false)
        .propose_adds(adds);
    let builder = if let Some(context) = context {
        builder.propose_group_context_extensions(context).unwrap()
    } else {
        builder
    };
    let provider = mls.provider();
    builder
        .load_psks(provider.storage())
        .unwrap()
        .build(provider.rand(), provider.crypto(), &mls.signer, |_| true)
        .unwrap()
        .stage_commit(provider)
        .unwrap()
        .commit()
        .tls_serialize_detached()
        .unwrap()
}

#[test]
fn an_admin_only_group_refuses_a_members_add() {
    let mut pair = pair(13);
    let entrant = device(5, 6);
    let add = claim(&pair.guest, &entrant);
    let refused = pair.guest.commit(
        &mut pair.guest_group,
        &Change {
            adds: vec![add.clone()],
            ..Change::default()
        },
    );
    assert!(matches!(refused, Err(MlsError::Policy)));
    assert!(pair.guest_group.pending_commit().is_none());

    let mut refs = leaf_refs(&pair.guest_group);
    refs.0
        .insert(b64url(add.0.leaf_node().signature_key().as_slice()), add.1);
    let context = ext::extensions(group_state(&pair.guest_group).as_ref(), &refs).unwrap();
    let raw = raw_commit(
        &pair.guest,
        &mut pair.guest_group,
        vec![add.0],
        Some(context),
    );
    let epoch = pair.host_group.epoch();
    assert!(matches!(
        pair.host.process(&mut pair.host_group, &raw),
        Err(MlsError::Policy)
    ));
    assert_eq!(pair.host_group.epoch(), epoch);
}

#[test]
fn anyone_adds_in_a_small_group() {
    let mut pair = pair(12);
    let entrant = device(5, 6);
    let added = pair
        .guest
        .commit(
            &mut pair.guest_group,
            &Change {
                adds: vec![claim(&pair.guest, &entrant)],
                ..Change::default()
            },
        )
        .unwrap();
    pair.host
        .process(&mut pair.host_group, &added.commit)
        .unwrap();
    let joined = entrant.join(&added.welcome.unwrap(), None).unwrap().0;
    assert_eq!(leaf_refs(&joined), leaf_refs(&pair.host_group));
    assert_eq!(joined.members().count(), 3);
}

fn guest_settings(
    pair: &mut Pair,
    edit: impl FnOnce(&mut GroupState),
) -> Result<crate::mls::commit::Commit, MlsError> {
    let mut state = group_state(&pair.guest_group).unwrap();
    edit(&mut state);
    pair.guest.commit(
        &mut pair.guest_group,
        &Change {
            state: Some(state),
            ..Change::default()
        },
    )
}

#[test]
fn a_rename_needs_change_settings() {
    let mut restricted = pair(13);
    assert!(matches!(
        guest_settings(&mut restricted, |state| state.name = "New".into()),
        Err(MlsError::Policy)
    ));
    let mut open = pair(12);
    let rename = guest_settings(&mut open, |state| state.name = "New".into()).unwrap();
    open.host
        .process(&mut open.host_group, &rename.commit)
        .unwrap();
    assert_eq!(group_state(&open.host_group).unwrap().name, "New");
}

#[test]
fn only_an_admin_changes_permissions() {
    let mut pair = pair(12);
    assert!(matches!(
        guest_settings(&mut pair, |state| state.send_messages = Who::Admins),
        Err(MlsError::Policy)
    ));
    let mut state = group_state(&pair.host_group).unwrap();
    state.send_messages = Who::Admins;
    let changed = pair
        .host
        .commit(
            &mut pair.host_group,
            &Change {
                state: Some(state),
                ..Change::default()
            },
        )
        .unwrap();
    pair.guest
        .process(&mut pair.guest_group, &changed.commit)
        .unwrap();
    assert_eq!(
        group_state(&pair.guest_group).unwrap().send_messages,
        Who::Admins
    );
}

#[test]
fn a_self_remove_is_always_allowed() {
    let mut pair = pair(13);
    let index = pair.host_group.own_leaf_index();
    let (leave, _) = pair
        .host_group
        .propose_remove_member(pair.host.provider(), &pair.host.signer, index)
        .unwrap();
    let bytes = leave.tls_serialize_detached().unwrap();
    pair.guest.process(&mut pair.guest_group, &bytes).unwrap();
    let removal = pair
        .guest
        .commit(
            &mut pair.guest_group,
            &Change {
                removes: vec![index],
                ..Change::default()
            },
        )
        .unwrap();
    assert_eq!(removal.removed_refs, ["host@cell"]);
    pair.host
        .process(&mut pair.host_group, &removal.commit)
        .unwrap();
    assert!(!pair.host_group.is_active());
    pair.guest.merge(&mut pair.guest_group).unwrap();
    assert!(group_state(&pair.guest_group).unwrap().admins.is_empty());

    let guest = b64url(&pair.guest.identity);
    let recover = guest_settings(&mut pair, |state| state.admins.push(guest)).unwrap();
    assert!(recover.welcome.is_none());
}

#[test]
fn an_unrelated_commit_does_not_consume_a_pending_leave() {
    let mut pair = pair(12);
    let index = pair.host_group.own_leaf_index();
    let (leave, _) = pair
        .host_group
        .propose_remove_member(pair.host.provider(), &pair.host.signer, index)
        .unwrap();
    pair.guest
        .process(
            &mut pair.guest_group,
            &leave.tls_serialize_detached().unwrap(),
        )
        .unwrap();
    assert_eq!(pair.guest_group.pending_proposals().count(), 1);
    let rename = guest_settings(&mut pair, |s| s.name = "Renamed".into()).unwrap();
    assert!(rename.removed_refs.is_empty());
    pair.host
        .process(&mut pair.host_group, &rename.commit)
        .unwrap();
    assert!(pair.host_group.is_active());
    assert_eq!(pair.host_group.members().count(), 2);
}

#[test]
fn a_commit_without_new_refs_is_refused() {
    let mut pair = pair(12);
    let entrant = device(5, 6);
    let (package, _) = claim(&pair.host, &entrant);
    let raw = raw_commit(&pair.host, &mut pair.host_group, vec![package], None);
    assert!(matches!(
        pair.guest.process(&mut pair.guest_group, &raw),
        Err(MlsError::Policy)
    ));
}

#[test]
fn refs_for_a_leaf_not_in_the_tree_are_refused() {
    let mut pair = pair(12);
    let mut refs = leaf_refs(&pair.host_group);
    refs.0.insert(b64url(&[17; 32]), "extra@cell".into());
    let context = ext::extensions(group_state(&pair.host_group).as_ref(), &refs).unwrap();
    let raw = raw_commit(&pair.host, &mut pair.host_group, vec![], Some(context));
    assert!(matches!(
        pair.guest.process(&mut pair.guest_group, &raw),
        Err(MlsError::Policy)
    ));
}

#[test]
fn stripping_a_required_payload_is_not_a_legacy_commit() {
    for remove_state in [true, false] {
        let mut pair = pair(12);
        let context = if remove_state {
            ext::extensions(None, &leaf_refs(&pair.host_group)).unwrap()
        } else {
            Extensions::single(Extension::RequiredCapabilities(ext::required())).unwrap()
        };
        let raw = raw_commit(&pair.host, &mut pair.host_group, vec![], Some(context));
        assert!(matches!(
            pair.guest.process(&mut pair.guest_group, &raw),
            Err(MlsError::Policy)
        ));
    }
}

#[test]
fn a_member_cannot_post_where_only_admins_post() {
    let mut pair = pair(13);
    let message = pair
        .guest
        .encrypt(&mut pair.guest_group, b"not permitted")
        .unwrap();
    assert!(matches!(
        pair.host.process(&mut pair.host_group, &message),
        Ok(crate::mls::Processed::Application {
            may_post: false,
            ..
        })
    ));
    let message = pair
        .host
        .encrypt(&mut pair.host_group, b"permitted")
        .unwrap();
    assert!(matches!(
        pair.guest.process(&mut pair.guest_group, &message),
        Ok(crate::mls::Processed::Application { may_post: true, .. })
    ));
}

#[test]
fn a_photo_over_8_kib_or_not_base64url_is_refused() {
    let mut pair = pair(12);
    for photo in [b64url(&[0; 8193]), "+/8=".into()] {
        assert!(matches!(
            guest_settings(&mut pair, |state| state.photo = Some(photo)),
            Err(MlsError::Policy)
        ));
    }
    let photo = b64url(&[0; 8192]);
    let changed = guest_settings(&mut pair, |state| state.photo = Some(photo.clone())).unwrap();
    pair.host
        .process(&mut pair.host_group, &changed.commit)
        .unwrap();
    assert_eq!(group_state(&pair.host_group).unwrap().photo, Some(photo));
}

#[test]
fn a_member_adds_another_members_new_device() {
    let mut pair = pair(13);
    let second_device = device(1, 7);
    let add = pair
        .guest
        .commit(
            &mut pair.guest_group,
            &Change {
                adds: vec![claim(&pair.guest, &second_device)],
                ..Change::default()
            },
        )
        .unwrap();
    pair.host
        .process(&mut pair.host_group, &add.commit)
        .unwrap();
    assert_eq!(pair.host_group.members().count(), 3);
    let joined = second_device.join(&add.welcome.unwrap(), None).unwrap().0;
    let state = group_state(&joined).unwrap();
    assert!(state.is_admin(&second_device.identity));
}

#[test]
fn a_staged_add_checks_the_package_digest_and_cell_host() {
    let mut pair = pair(12);
    let entrant = device(5, 6);
    let (package, reference) = claim(&pair.host, &entrant);
    let (digest, _) = reference.split_once('@').unwrap();
    for invalid in [
        crate::tokens::key_package_ref(b"another package", "cell"),
        format!("{digest}@cell/path"),
    ] {
        assert!(matches!(
            pair.host.commit(
                &mut pair.host_group,
                &Change {
                    adds: vec![(package.clone(), invalid)],
                    ..Change::default()
                },
            ),
            Err(MlsError::Policy)
        ));
    }
    pair.host
        .commit(
            &mut pair.host_group,
            &Change {
                adds: vec![(package, reference)],
                ..Change::default()
            },
        )
        .unwrap();
}
