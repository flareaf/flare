//! Engagement seat and close policy against genuine MLS frames, including
//! frames made without Flare's local send guards (agents.md A8, A10;
//! envelopes.md E4; keys.md K13).

#![allow(clippy::unwrap_used, clippy::panic)]

use ed25519_dalek::SigningKey;
use openmls::prelude::tls_codec::Serialize as _;
use openmls::prelude::*;
use openmls_traits::OpenMlsProvider;

use crate::agent_card::{AgentCard, AiLine, Role};
use crate::clock::unix_seconds;
use crate::codec::b64url;
use crate::credential::{self, Kind};
use crate::engagement::{Grant, seat, sign_grant};
use crate::mls::{
    self, Change, EngagementState, GroupState, Leaf, LeafRefs, Mls, MlsError, Processed,
};

impl Mls {
    /// As `process`, installing the delivery references `refs` names (also
    /// for legacy_tests.rs).
    pub(crate) fn process_refs(
        &self,
        group: &mut MlsGroup,
        bytes: &[u8],
        refs: Option<&LeafRefs>,
    ) -> Result<Processed, MlsError> {
        self.process_with_legacy_refs(group, bytes, refs, false)
    }
}

fn key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

fn device(seed: u8) -> Mls {
    Mls::new(&key(seed), &key(seed + 1), vec![]).unwrap()
}

fn fixture() -> (Mls, MlsGroup) {
    let sponsor = device(1);
    let id = b"engagement policy fixture";
    let grant = sign_grant(
        &key(1),
        &Grant {
            v: 1,
            sponsor: b64url(key(1).verifying_key().as_bytes()),
            agent_key: b64url(key(9).verifying_key().as_bytes()),
            group: b64url(id),
            roles: vec![Role::Read, Role::Send],
            closes_at: unix_seconds() + 86_400,
        },
    )
    .unwrap();
    let mut state = GroupState::new("Engagement", key(1).verifying_key().as_bytes(), 2);
    state.engagement = Some(EngagementState {
        grant: b64url(&grant),
        seat: b64url(&seat(&[7; 32])),
        lander_digest: b64url(&[8; 32]),
        closed: false,
    });
    let group = sponsor
        .create_engagement_room(id, &state, "sponsor@cell.test")
        .unwrap();
    (sponsor, group)
}

/// An attacker does not call Mls::commit, which validates its own work.
fn unchecked_state(mls: &Mls, group: &mut MlsGroup, state: &GroupState) -> Vec<u8> {
    let refs = mls::admitted_refs(group).unwrap();
    let extensions = mls::ext::extensions(Some(state), &refs).unwrap();
    group
        .commit_builder()
        .propose_group_context_extensions(extensions)
        .unwrap()
        .load_psks(mls.provider().storage())
        .unwrap()
        .build(
            mls.provider().rand(),
            mls.provider().crypto(),
            &mls.signer,
            |_| true,
        )
        .unwrap()
        .stage_commit(mls.provider())
        .unwrap()
        .into_commit()
        .tls_serialize_detached()
        .unwrap()
}

#[test]
fn engagement_lifecycle_seat_requires_secret_person_and_exactly_one_join() {
    let (sponsor, mut group) = fixture();
    let client = device(3);
    let (info, tree) = sponsor.join_material(&group).unwrap();
    for wrong in [vec![], vec![0; 32], b64url(&[7; 32]).into_bytes()] {
        let (_, wire) = client.external_join(&info, &tree, &wrong).unwrap();
        assert!(matches!(
            sponsor.process(&mut group, &wire),
            Err(MlsError::Policy)
        ));
    }
    let (_, joined) = client.external_join(&info, &tree, &[7; 32]).unwrap();
    assert!(
        matches!(sponsor.process(&mut group, &joined), Ok(Processed::Commit { evidence, .. }) if evidence.external && evidence.added.len() == 1)
    );
    let (info, tree) = sponsor.join_material(&group).unwrap();
    let (_, second) = device(5).external_join(&info, &tree, &[7; 32]).unwrap();
    assert!(matches!(
        sponsor.process(&mut group, &second),
        Err(MlsError::Policy)
    ));

    // Even with the secret, an agent credential cannot take the seat.
    let (sponsor, mut group) = fixture();
    let (info, tree) = sponsor.join_material(&group).unwrap();
    let card = AgentCard {
        v: 1,
        agent_key: b64url(key(9).verifying_key().as_bytes()),
        sponsor: b64url(key(1).verifying_key().as_bytes()),
        label: "Agent".into(),
        host: "test".into(),
        ai: AiLine {
            name: "Test".into(),
            vendor: "Test".into(),
            proven_url: None,
        },
        roles: vec![Role::Read, Role::Send],
        chats: Vec::new(),
        expires_at: unix_seconds() + 3600,
    };
    let wire = crate::agent_card::sign(&key(1), &card).unwrap();
    let envelope = credential::build(
        &key(1),
        &key(9).verifying_key(),
        Kind::Agent,
        Some(card.expires_at),
    );
    let agent = Mls::for_agent(&key(9), envelope, &wire, vec![]).unwrap();
    let (info, tree) = super::parse(&info, &tree).unwrap();
    let (_, bundle) = MlsGroup::external_commit_builder()
        .with_config(mls::join_config())
        .with_ratchet_tree(tree)
        .with_aad(vec![7; 32])
        .build_group(agent.provider(), info, agent.credential.clone())
        .unwrap()
        .leaf_node_parameters(
            LeafNodeParameters::builder()
                .with_capabilities(mls::capabilities())
                .build(),
        )
        .load_psks(agent.provider().storage())
        .unwrap()
        .build(
            agent.provider().rand(),
            agent.provider().crypto(),
            &agent.signer,
            |_| true,
        )
        .unwrap()
        .finalize(agent.provider())
        .unwrap();
    let bytes = bundle.into_commit().tls_serialize_detached().unwrap();
    assert!(matches!(
        sponsor.process(&mut group, &bytes),
        Err(MlsError::Policy)
    ));
}

#[test]
fn engagement_lifecycle_client_close_requires_done_and_closed_never_reopens() {
    let (sponsor, mut group) = fixture();
    let client = device(3);
    let (info, tree) = sponsor.join_material(&group).unwrap();
    let (mut joined, wire) = client.external_join(&info, &tree, &[7; 32]).unwrap();
    sponsor.process(&mut group, &wire).unwrap();
    let mut closed = mls::group_state(&joined).unwrap();
    closed.engagement.as_mut().unwrap().closed = true;
    let attack = unchecked_state(&client, &mut joined, &closed);
    assert!(matches!(
        sponsor.process(&mut group, &attack),
        Err(MlsError::Policy)
    ));
    // A second, independently built closing commit is authorized once both
    // sides are done; it also merges, closing the room on the sponsor too.
    joined
        .clear_pending_commit(client.provider().storage())
        .unwrap();
    let attack = unchecked_state(&client, &mut joined, &closed);
    assert!(matches!(
        sponsor.process_with_legacy_refs(&mut group, &attack, None, true),
        Ok(Processed::Commit { .. })
    ));
    client.merge(&mut joined).unwrap();
    let mut reopened = closed.clone();
    reopened.engagement.as_mut().unwrap().closed = false;
    let attack = unchecked_state(&client, &mut joined, &reopened);
    assert!(matches!(
        sponsor.process_with_legacy_refs(&mut group, &attack, None, true),
        Err(MlsError::Policy)
    ));
    let (info, tree) = sponsor.join_material(&group).unwrap();
    let (_, join_closed) = device(5).external_join(&info, &tree, &[7; 32]).unwrap();
    assert!(matches!(
        sponsor.process(&mut group, &join_closed),
        Err(MlsError::Policy)
    ));
}

#[test]
fn engagement_lifecycle_sponsor_can_close_without_done_and_refs_stay_exact() {
    let (sponsor, mut group) = fixture();
    let client = device(3);
    let (info, tree) = sponsor.join_material(&group).unwrap();
    let (mut joined, wire) = client.external_join(&info, &tree, &[7; 32]).unwrap();
    sponsor.process(&mut group, &wire).unwrap();
    let change = crate::engagement::close_change(&group).unwrap().unwrap();
    let close = sponsor.commit(&mut group, &change).unwrap();
    assert!(matches!(
        client.process(&mut joined, &close.commit),
        Ok(Processed::Commit { .. })
    ));
    // Exactly the one admitted non-sponsor leaf may lack a delivery ref.
    let state = mls::group_state(&joined).unwrap();
    let leaves: Vec<_> = mls::members(&joined)
        .map(|member| member.unwrap().1)
        .collect();
    let refs = mls::admitted_refs(&joined).unwrap();
    assert!(mls::ext::check_refs(Some(&state), &refs, leaves.iter()).is_ok());
    assert!(mls::ext::check_refs(None, &refs, leaves.iter()).is_err());
    let second = Leaf {
        identity: key(5).verifying_key().to_bytes(),
        subject_key: key(6).verifying_key().to_bytes(),
        kind: Kind::Device,
        not_after: None,
    };
    assert!(mls::ext::check_refs(Some(&state), &refs, leaves.iter().chain([&second])).is_err());
    assert!(mls::ext::check_refs(Some(&state), &LeafRefs::default(), leaves.iter()).is_err());
    assert!(crate::engagement::close_change(&joined).unwrap().is_none());
    // Agent-removal alone is not a close, and arbitrary changes to immutable
    // grant fields are refused even when the sender is the sponsor.
    sponsor.merge(&mut group).unwrap();
    let mut changed = mls::group_state(&group).unwrap();
    changed.engagement.as_mut().unwrap().seat = b64url(&[0; 32]);
    assert!(matches!(
        sponsor.commit(
            &mut group,
            &Change {
                state: Some(changed),
                ..Change::default()
            }
        ),
        Err(MlsError::Policy)
    ));
}
