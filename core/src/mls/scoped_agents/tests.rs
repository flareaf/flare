//! Scoped admission and authenticated private proposals (envelopes.md E1, E4;
//! agents.md A3, A4; delivery.md D20; ARCHITECTURE.md §6).

#![allow(clippy::unwrap_used)]

use openmls::prelude::tls_codec::Deserialize as _;
use openmls::prelude::{MlsMessageBodyIn, MlsMessageIn, Proposal};

use super::super::tests::{key, welcome};
use super::super::{Change, Processed};
use super::*;
use crate::agent_card::{AiLine, Role};
use crate::credential;
use crate::tokens::key_package_ref;

fn person(identity: u8, device: u8) -> Mls {
    Mls::new(&key(identity), &key(device), Vec::new()).unwrap()
}

fn candidate(sponsor: u8, chat: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let sponsor = key(sponsor);
    let device = key(50);
    let end = u64::MAX - 1;
    let card = agent_card::sign(
        &sponsor,
        &AgentCard {
            v: 1,
            agent_key: b64url(device.verifying_key().as_bytes()),
            sponsor: b64url(sponsor.verifying_key().as_bytes()),
            label: "Deploy agent".into(),
            host: "build host".into(),
            ai: AiLine {
                name: "AI service".into(),
                vendor: "Model vendor".into(),
                proven_url: None,
            },
            roles: vec![Role::Read],
            chats: vec![b64url(chat)],
            expires_at: end,
        },
    )
    .unwrap();
    let envelope = credential::build(&sponsor, &device.verifying_key(), Kind::Agent, Some(end));
    let agent = Mls::for_agent(&device, envelope, &card, Vec::new()).unwrap();
    (agent.key_package(false).unwrap().0, card)
}

fn change(host: &Mls, sponsor: u8, scope: &[u8]) -> (Change, Vec<u8>) {
    let (raw, card) = candidate(sponsor, scope);
    let package = host
        .claimed_agent_package(
            &raw,
            key(sponsor).verifying_key().as_bytes(),
            key(50).verifying_key().as_bytes(),
            &card,
        )
        .unwrap();
    (
        Change {
            adds: vec![(package, key_package_ref(&raw, "cell.test"))],
            agent_cards: vec![card],
            ..Default::default()
        },
        raw,
    )
}

#[test]
fn private_agent_proposal_preserves_a_pending_leave_and_binds_the_sender_and_package() {
    let host = person(1, 2);
    let guest = person(3, 4);
    let mut group = host.create_group(None, "creator@cell.test").unwrap();
    let (mut joined, _, _) = guest
        .join(&welcome(&host, &mut group, &guest), None)
        .unwrap();
    let leave = guest.propose_leave(&mut joined).unwrap();
    assert!(matches!(
        host.process(&mut group, &leave[0]),
        Ok(Processed::Proposal {
            self_remove: true,
            ..
        })
    ));
    let group_id = group.group_id().as_slice().to_vec();
    let (change, raw) = change(&host, 1, &group_id);
    let wire = host.propose_agent(&mut group, &change.adds[0].0).unwrap();
    assert!(matches!(
        MlsMessageIn::tls_deserialize_exact(&wire)
            .unwrap()
            .extract(),
        MlsMessageBodyIn::PrivateMessage(_)
    ));
    let retained: Vec<_> = group
        .pending_proposals()
        .map(|queued| queued.proposal())
        .collect();
    assert!(matches!(retained.as_slice(), [Proposal::Remove(_)]));

    let binding = match guest.process(&mut joined, &wire).unwrap() {
        Processed::AgentProposed(binding) => Some(binding),
        _ => None,
    }
    .unwrap();
    assert_eq!(binding.sponsor, host.identity);
    assert_eq!(binding.proposer, key(2).verifying_key().to_bytes());
    assert_eq!(binding.agent_key, key(50).verifying_key().to_bytes());
    assert_eq!(binding.package_digest, sha256(&raw));
    assert_eq!(binding.expires_at, u64::MAX - 1);
    assert!(
        joined
            .pending_proposals()
            .all(|queued| !matches!(queued.proposal(), Proposal::Add(_)))
    );
    let signed = &change.agent_cards[0];
    assert!(binding.verify_card(&group_id, None, signed, 1).is_ok());
    assert_eq!(
        binding.verify_card(b"different group id", None, signed, 1),
        Err(MlsError::Policy)
    );
    assert_eq!(
        binding.verify_card(&group_id, None, signed, binding.expires_at),
        Err(MlsError::Leaf)
    );
}

#[test]
fn a_private_offer_from_someone_other_than_the_sponsor_is_refused() {
    let sponsor = person(1, 2);
    let guest = person(3, 4);
    let mut hosted = sponsor.create_group(None, "creator@cell.test").unwrap();
    let (mut joined, _, _) = guest
        .join(&welcome(&sponsor, &mut hosted, &guest), None)
        .unwrap();
    let (add, _) = change(&sponsor, 1, hosted.group_id().as_slice());
    let (wire, _) = joined
        .propose_add_member(guest.provider(), &guest.signer, &add.adds[0].0)
        .unwrap();
    let wire = wire.tls_serialize_detached().unwrap();
    assert!(matches!(
        sponsor.process(&mut hosted, &wire),
        Err(MlsError::Policy)
    ));
    assert!(hosted.pending_proposals().next().is_none());
}

#[test]
fn agent_admission_refuses_another_sponsor_another_scope_and_forbid() {
    let host = person(1, 2);
    let mut state = GroupState::new("Room", &host.identity, 2);
    state.agents = AgentPolicy::Allow;
    let mut group = host
        .create_group(Some(&state), "creator@cell.test")
        .unwrap();
    let id = group.group_id().as_slice().to_vec();
    for (sponsor, scope) in [(3, id.as_slice()), (1, b"delivery-id@cell.test")] {
        let (change, _) = change(&host, sponsor, scope);
        assert!(matches!(
            host.commit(&mut group, &change),
            Err(MlsError::Policy)
        ));
    }
    state.agents = AgentPolicy::Forbid;
    let mut group = host.create_group(Some(&state), "forbid@cell.test").unwrap();
    let id = group.group_id().as_slice().to_vec();
    let (change, _) = change(&host, 1, &id);
    assert!(matches!(
        host.commit(&mut group, &change),
        Err(MlsError::Policy)
    ));
    assert_eq!(
        host.propose_agent(&mut group, &change.adds[0].0),
        Err(MlsError::Policy)
    );
}

#[test]
fn a_scoped_agent_does_not_turn_a_people_direct_into_a_named_or_private_agent_room() {
    let host = person(1, 2);
    let guest = person(3, 4);
    let mut group = host.create_group(None, "creator@cell.test").unwrap();
    let id = group.group_id().as_slice().to_vec();
    let (add, _) = change(&host, 1, &id);
    assert_eq!(
        host.propose_agent(&mut group, &add.adds[0].0),
        Err(MlsError::Policy)
    );
    assert!(matches!(
        host.commit(&mut group, &add),
        Err(MlsError::Policy)
    ));

    let (mut joined, _, _) = guest
        .join(&welcome(&host, &mut group, &guest), None)
        .unwrap();
    let commit = host.commit(&mut group, &add).unwrap();
    host.merge(&mut group).unwrap();
    assert!(matches!(
        guest.process(&mut joined, &commit.commit),
        Ok(Processed::Commit { .. })
    ));
    assert_eq!(joined.group_id().as_slice(), id);
    assert!(ext::group_state(&joined).is_none());
    let humans: BTreeSet<_> = members(&joined)
        .map(|leaf| leaf.unwrap().1)
        .filter(|leaf| leaf.kind == Kind::Device)
        .map(|leaf| leaf.identity)
        .collect();
    assert_eq!(humans, BTreeSet::from([host.identity, guest.identity]));

    let outsider = person(5, 6);
    let (raw, _) = outsider.key_package(false).unwrap();
    let package = host
        .claimed_person_package(&raw, &outsider.identity)
        .unwrap();
    let third = Change {
        adds: vec![(package, key_package_ref(&raw, "cell.test"))],
        ..Default::default()
    };
    assert!(matches!(
        host.commit(&mut group, &third),
        Err(MlsError::Policy)
    ));

    let guest_sibling = person(3, 7);
    let new_welcome = welcome(&host, &mut group, &guest_sibling);
    let (sibling_group, others, state) = guest_sibling.join(&new_welcome, None).unwrap();
    assert_eq!(sibling_group.group_id().as_slice(), id);
    assert_eq!(others, [host.identity]);
    assert!(state.is_none());
}

#[test]
fn forbidding_agents_requires_their_removal_in_the_same_commit() {
    let host = person(1, 2);
    let guest = person(3, 4);
    let mut state = GroupState::new("Room", &host.identity, 2);
    state.agents = AgentPolicy::Allow;
    let mut group = host
        .create_group(Some(&state), "creator@cell.test")
        .unwrap();
    let (mut joined, _, _) = guest
        .join(&welcome(&host, &mut group, &guest), None)
        .unwrap();
    let (add, _) = change(&host, 1, group.group_id().as_slice());
    let commit = host.commit(&mut group, &add).unwrap();
    host.merge(&mut group).unwrap();
    assert!(matches!(
        guest.process(&mut joined, &commit.commit),
        Ok(Processed::Commit { .. })
    ));

    state.agents = AgentPolicy::Forbid;
    let mut prohibit = Change {
        state: Some(state),
        ..Default::default()
    };
    assert!(matches!(
        host.commit(&mut group, &prohibit),
        Err(MlsError::Policy)
    ));
    let agent = key(50).verifying_key().to_bytes();
    prohibit.removes = super::super::leaves_of(&group, &agent);
    let commit = host.commit(&mut group, &prohibit).unwrap();
    assert_eq!(commit.removed_refs, [add.adds[0].1.as_str()]);
    assert!(matches!(
        guest.process(&mut joined, &commit.commit),
        Ok(Processed::Commit { .. })
    ));
    assert!(super::super::leaves_of(&joined, &agent).is_empty());
    assert_eq!(
        ext::group_state(&joined).unwrap().agents,
        AgentPolicy::Forbid
    );
}

#[test]
fn agent_removal_uses_settings_authority_and_counts_leaves_not_sponsors() {
    let sponsor = Leaf {
        identity: [1; 32],
        subject_key: [2; 32],
        kind: Kind::Device,
        not_after: None,
    };
    let editor = Leaf {
        identity: [3; 32],
        subject_key: [4; 32],
        ..sponsor
    };
    let stranger = Leaf {
        identity: [5; 32],
        subject_key: [6; 32],
        ..sponsor
    };
    let agent = Leaf {
        subject_key: [7; 32],
        kind: Kind::Agent,
        not_after: Some(100),
        ..sponsor
    };
    let mut state = GroupState::new("Room", &editor.identity, 20);
    assert!(may_remove_agent(Some(&state), &sponsor, &agent));
    assert!(may_remove_agent(Some(&state), &editor, &agent));
    assert!(!may_remove_agent(Some(&state), &stranger, &agent));
    assert!(!may_remove_agent(Some(&state), &agent, &agent));
    state.change_settings = ext::Who::Everyone;
    assert!(may_remove_agent(Some(&state), &stranger, &agent));
    assert_eq!(check_agent_count(Some(&state), 100), Ok(()));
    assert_eq!(check_agent_count(Some(&state), 101), Err(MlsError::Policy));
    state.agents = AgentPolicy::Forbid;
    assert_eq!(check_agent_count(Some(&state), 1), Err(MlsError::Policy));
    assert_eq!(check_agent_count(Some(&state), 0), Ok(()));
}
