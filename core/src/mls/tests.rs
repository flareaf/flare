//! MLS leaf and removal coverage (docs/guidelines/envelopes.md E4;
//! docs/guidelines/keys.md K2; docs/guidelines/agents.md A3).

#![allow(clippy::unwrap_used)]

use ed25519_dalek::SigningKey;

use super::agent_tests::AgentFixture;
use super::*;

impl Mls {
    pub(crate) fn remove_for_test(&self, group: &mut MlsGroup, identity: &[u8; 32]) -> Vec<u8> {
        let index = members(group)
            .find_map(|leaf| {
                let (index, leaf) = leaf.unwrap();
                (member_key(&leaf) == *identity).then_some(index)
            })
            .unwrap();
        let commit = self
            .commit(
                group,
                &Change {
                    removes: vec![index],
                    ..Change::default()
                },
            )
            .unwrap();
        self.merge(group).unwrap();
        commit.commit
    }
}

pub(super) fn key(byte: u8) -> SigningKey {
    SigningKey::from_bytes(&[byte; 32])
}

fn leaf(kind: Kind, end: Option<u64>) -> Credential {
    BasicCredential::new(credential::build(
        &key(1),
        &key(2).verifying_key(),
        kind,
        end,
    ))
    .into()
}

#[test]
fn a_leaf_names_its_kind_and_end() {
    assert_eq!(
        check_leaf_at(
            &leaf(Kind::Agent, Some(2_000)),
            key(2).verifying_key().as_bytes(),
            1_999
        ),
        Ok(Leaf {
            identity: key(1).verifying_key().to_bytes(),
            subject_key: key(2).verifying_key().to_bytes(),
            kind: Kind::Agent,
            not_after: Some(2_000),
        }),
    );
}

#[test]
fn an_ended_leaf_is_refused() {
    for now in [2_000, 2_001] {
        assert_eq!(
            check_leaf_at(
                &leaf(Kind::Agent, Some(2_000)),
                key(2).verifying_key().as_bytes(),
                now
            ),
            Err(MlsError::Leaf),
        );
    }
}

#[test]
fn a_device_leaf_never_ends() {
    let leaf = check_leaf_at(
        &leaf(Kind::Device, None),
        key(2).verifying_key().as_bytes(),
        u64::MAX,
    )
    .unwrap();
    assert_eq!((leaf.kind, leaf.not_after), (Kind::Device, None));
}

pub(super) fn welcome(host: &Mls, group: &mut MlsGroup, guest: &Mls) -> Vec<u8> {
    let (bytes, _) = guest.key_package(false).unwrap();
    let package = host
        .claimed_person_package(&bytes, &guest.identity)
        .unwrap();
    let commit = host
        .commit(
            group,
            &Change {
                adds: vec![(package, crate::tokens::key_package_ref(&bytes, "cell.test"))],
                ..Change::default()
            },
        )
        .unwrap();
    host.merge(group).unwrap();
    commit.welcome.unwrap()
}

#[test]
fn a_removed_member_sees_removed_and_can_join_again() {
    let ana = Mls::new(&key(1), &key(2), vec![]).unwrap();
    let ben = Mls::new(&key(3), &key(4), vec![]).unwrap();
    let mut group = ana.create_group(None, "creator@cell.test").unwrap();
    let (mut joined, _, _) = ben.join(&welcome(&ana, &mut group, &ben), None).unwrap();
    let commit = ana.remove_for_test(&mut group, &ben.identity);
    assert!(matches!(
        ben.process(&mut joined, &commit),
        Ok(Processed::Removed { evidence })
            if evidence.committer == key(2).verifying_key().to_bytes()
                && evidence.removed == [key(4).verifying_key().to_bytes()]
                && evidence.added.is_empty()
    ));
    assert!(!joined.is_active());
    let id = joined.group_id().clone();
    assert!(!ben.load_group(id.as_slice()).unwrap().unwrap().is_active());
    let (staged, _, _, _) = ben
        .stage_ordinary_welcome(&welcome(&ana, &mut group, &ben), None, Some(&joined))
        .unwrap();
    let rejoined = ben.install_welcome(staged, Some(joined)).unwrap();
    assert!(rejoined.is_active());
    assert_eq!(rejoined.group_id(), &id);
}

#[test]
fn a_fresh_package_does_not_allow_a_welcome_at_the_current_epoch() {
    let (identity, device) = (key(1), key(2));
    let ana = Mls::new(&identity, &device, vec![]).unwrap();
    let ben = Mls::new(&key(3), &key(4), vec![]).unwrap();
    let mut group = ana.create_group(None, "creator@cell.test").unwrap();
    let fork = Mls::new(&identity, &device, ana.changes().unwrap().upserts).unwrap();
    let mut same_epoch = fork
        .load_group(group.group_id().as_slice())
        .unwrap()
        .unwrap();
    let (active, _, _) = ben.join(&welcome(&ana, &mut group, &ben), None).unwrap();
    let second = welcome(&fork, &mut same_epoch, &ben);
    assert_eq!(same_epoch.epoch(), active.epoch());
    assert!(matches!(
        ben.stage_ordinary_welcome(&second, None, Some(&active)),
        Err(MlsError::Outdated)
    ));
}

#[test]
fn a_sibling_of_an_admin_can_remove_its_leaf_but_a_peer_cannot() {
    let host = Mls::new(&key(1), &key(2), vec![]).unwrap();
    let sibling = Mls::new(&key(1), &key(3), vec![]).unwrap();
    let peer = Mls::new(&key(4), &key(5), vec![]).unwrap();
    let state = GroupState::new("Group", &host.identity, 12);
    let mut group = host
        .create_group(Some(&state), "creator@cell.test")
        .unwrap();
    let mut peer_group = peer
        .join(&welcome(&host, &mut group, &peer), None)
        .unwrap()
        .0;
    let (bytes, _) = sibling.key_package(false).unwrap();
    let add = host
        .commit(
            &mut group,
            &Change {
                adds: vec![(
                    host.claimed_person_package(&bytes, &host.identity).unwrap(),
                    crate::tokens::key_package_ref(&bytes, "cell.test"),
                )],
                ..Change::default()
            },
        )
        .unwrap();
    host.merge(&mut group).unwrap();
    let sibling_key = key(3).verifying_key().to_bytes();
    assert!(matches!(
        peer.process(&mut peer_group, &add.commit),
        Ok(Processed::Commit { evidence, .. })
            if evidence.added == [sibling_key] && evidence.removed.is_empty()
    ));
    let mut sibling_group = sibling.join(&add.welcome.unwrap(), None).unwrap().0;
    let remove = Change {
        removes: vec![group.own_leaf_index()],
        ..Change::default()
    };
    assert!(matches!(
        peer.commit(&mut peer_group, &remove),
        Err(MlsError::Policy)
    ));
    let accepted = sibling.commit(&mut sibling_group, &remove).unwrap();
    assert_eq!(accepted.removed_refs, ["creator@cell.test"]);
    assert!(matches!(
        peer.process(&mut peer_group, &accepted.commit),
        Ok(Processed::Commit { committer, evidence, .. })
            if committer == host.identity
                && evidence.committer == sibling_key
                && evidence.removed == [key(2).verifying_key().to_bytes()]
    ));
    assert!(group_state(&peer_group).unwrap().is_admin(&host.identity));
    assert_eq!(peer_group.members().count(), 2);
}

#[test]
fn an_expired_member_cannot_send_or_commit_but_can_be_removed() {
    let ana = Mls::new(&key(1), &key(2), vec![]).unwrap();
    let end = u64::MAX;
    let state = GroupState::new("Expiry", &ana.identity, 3);
    let mut group = ana.create_group(Some(&state), "creator@cell.test").unwrap();
    let fixture = AgentFixture::new(1, 4, end).scoped_to(&group);
    let ben = fixture.client();
    let add = ana.commit(&mut group, &fixture.add(&ana, &ben)).unwrap();
    ana.merge(&mut group).unwrap();
    let (mut joined, _, _) = ben.join(&add.welcome.unwrap(), None).unwrap();
    let bytes = ben.encrypt(&mut joined, b"text").unwrap();
    assert!(matches!(
        ana.process_at(&mut group, &bytes, end, None),
        Err(MlsError::Leaf)
    ));
    let commit = ben.commit(&mut joined, &Change::default()).unwrap().commit;
    assert!(matches!(
        ana.process_at(&mut group, &commit, end, None),
        Err(MlsError::Leaf)
    ));
    let third = Mls::new(&key(5), &key(6), vec![]).unwrap();
    let (mut third_group, _, _) = third
        .join(&welcome(&ana, &mut group, &third), None)
        .unwrap();
    let commit = ana.remove_for_test(&mut group, key(4).verifying_key().as_bytes());
    assert!(matches!(
        third.process_at(&mut third_group, &commit, end, None),
        Ok(Processed::Commit { .. })
    ));
}

#[test]
fn a_person_claim_refuses_an_agents_package() {
    let host = Mls::new(&key(1), &key(2), vec![]).unwrap();
    let agent = AgentFixture::new(3, 4, u64::MAX).client();
    let (bytes, _) = agent.key_package(false).unwrap();
    assert!(matches!(
        host.claimed_person_package(&bytes, &agent.identity),
        Err(MlsError::Leaf)
    ));
}

#[test]
fn an_older_message_authenticates_a_now_departed_agent() {
    let host = Mls::new(&key(1), &key(2), vec![]).unwrap();
    let state = GroupState::new("Group", &host.identity, 3);
    let mut group = host
        .create_group(Some(&state), "creator@cell.test")
        .unwrap();
    let fixture = AgentFixture::new(1, 4, u64::MAX).scoped_to(&group);
    let agent = fixture.client();
    let add = host
        .commit(&mut group, &fixture.add(&host, &agent))
        .unwrap();
    host.merge(&mut group).unwrap();
    let (mut joined, _, _) = agent.join(&add.welcome.unwrap(), None).unwrap();
    let epoch = group.epoch().as_u64();
    let bytes = agent.encrypt(&mut joined, b"before leaving").unwrap();
    host.remove_for_test(&mut group, key(4).verifying_key().as_bytes());

    assert!(matches!(
        host.process(&mut group, &bytes),
        Ok(Processed::Application {
            sender, epoch: received_epoch, kind: Kind::Agent, may_post: false, bytes,
            ..
        }) if received_epoch == epoch
            && sender == key(4).verifying_key().to_bytes()
            && bytes.as_slice() == b"before leaving"
    ));
}

#[test]
fn only_a_person_admin_grants_agent_posting_and_departure_prunes_it() {
    let host = Mls::new(&key(1), &key(2), vec![]).unwrap();
    let person = Mls::new(&key(3), &key(4), vec![]).unwrap();
    let mut state = GroupState::new("Group", &host.identity, 3);
    state.send_messages = Who::Admins;
    let mut group = host
        .create_group(Some(&state), "creator@cell.test")
        .unwrap();
    let fixture = AgentFixture::new(1, 6, u64::MAX).scoped_to(&group);
    let agent = fixture.client();
    let (mut person_group, _, _) = person
        .join(&welcome(&host, &mut group, &person), None)
        .unwrap();
    let add = host
        .commit(&mut group, &fixture.add(&host, &agent))
        .unwrap();
    host.merge(&mut group).unwrap();
    person.process(&mut person_group, &add.commit).unwrap();

    let agent_key = key(6).verifying_key().to_bytes();
    let mut invalid = state.clone();
    invalid
        .posting_agents
        .push(crate::codec::b64url(&person.identity));
    assert!(matches!(
        host.commit(
            &mut group,
            &Change {
                state: Some(invalid),
                ..Change::default()
            },
        ),
        Err(MlsError::Policy)
    ));
    state.posting_agents.push(crate::codec::b64url(&agent_key));
    let grant = Change {
        state: Some(state),
        ..Change::default()
    };
    assert!(matches!(
        person.commit(&mut person_group, &grant),
        Err(MlsError::Policy)
    ));
    let changed = host.commit(&mut group, &grant).unwrap();
    host.merge(&mut group).unwrap();
    person.process(&mut person_group, &changed.commit).unwrap();
    let state = group_state(&person_group).unwrap();
    assert!(state.may_post(&host.identity));
    assert!(state.may_post_as(&agent_key, Kind::Agent));
    assert!(!state.may_post(&agent_key));
    assert!(!state.may_post_as(&host.identity, Kind::Agent));

    let removed = person.remove_for_test(&mut person_group, &agent_key);
    host.process(&mut group, &removed).unwrap();
    assert!(group_state(&group).unwrap().posting_agents.is_empty());
}

/// What a shipped 1.0.x client uploads: today's capabilities plus `0xF1A6`,
/// which no group requires any more.
fn shipped_package(mls: &Mls) -> Vec<u8> {
    let today = capabilities();
    let mut extensions = today.extensions().to_vec();
    extensions.push(ExtensionType::Unknown(0xF1A6));
    let bundle = KeyPackage::builder()
        .leaf_node_capabilities(Capabilities::new(
            None,
            Some(&[SUITE]),
            Some(&extensions),
            None,
            Some(&[CredentialType::Basic]),
        ))
        .build(SUITE, mls.provider(), &mls.signer, mls.credential.clone())
        .unwrap();
    bundle.key_package().tls_serialize_detached().unwrap()
}

#[test]
fn a_group_admits_packages_with_and_without_the_retired_capability() {
    let host = Mls::new(&key(1), &key(2), vec![]).unwrap();
    let state = GroupState::new("Mixed", &host.identity, 3);
    let mut group = host
        .create_group(Some(&state), "creator@cell.test")
        .unwrap();
    let shipped = Mls::new(&key(3), &key(4), vec![]).unwrap();
    let current = Mls::new(&key(5), &key(6), vec![]).unwrap();
    let (today, _) = current.key_package(false).unwrap();
    for (member, bytes) in [(&shipped, shipped_package(&shipped)), (&current, today)] {
        let package = host
            .claimed_person_package(&bytes, &member.identity)
            .unwrap();
        let add = host
            .commit(
                &mut group,
                &Change {
                    adds: vec![(package, crate::tokens::key_package_ref(&bytes, "cell.test"))],
                    ..Change::default()
                },
            )
            .unwrap();
        host.merge(&mut group).unwrap();
        let (joined, people, _) = member.join(&add.welcome.unwrap(), None).unwrap();
        assert!(people.contains(&host.identity));
        assert_eq!(joined.epoch(), group.epoch());
    }
    assert_eq!(group.members().count(), 3);
}
