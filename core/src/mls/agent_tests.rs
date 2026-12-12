//! Real MLS admission and renewal of private cards (docs/guidelines/agents.md
//! A3, A5; docs/guidelines/envelopes.md E1, E4).

#![allow(clippy::unwrap_used)]

use ed25519_dalek::SigningKey;
use openmls::prelude::tls_codec::Serialize as _;

use super::tests::{key, welcome};
use super::*;
use crate::agent_card::{self, AgentCard, AiLine, Role};
use crate::codec::b64url;
use crate::tokens::key_package_ref;

const AGENT_CONTEXT: u16 = 0xF1A5;
#[path = "agent_tests/late_renewal.rs"]
mod late_renewal;

pub(super) struct AgentFixture {
    sponsor: SigningKey,
    device: SigningKey,
    card: AgentCard,
}

impl AgentFixture {
    pub(super) fn new(sponsor: u8, subject: u8, end: u64) -> Self {
        let (sponsor, device) = (key(sponsor), key(subject));
        let card = AgentCard {
            v: 1,
            agent_key: b64url(device.verifying_key().as_bytes()),
            sponsor: b64url(sponsor.verifying_key().as_bytes()),
            label: "Private deployment agent".into(),
            host: "private-build-laptop".into(),
            ai: AiLine {
                name: "Paired model".into(),
                vendor: "Model vendor".into(),
                proven_url: None,
            },
            roles: vec![Role::Read, Role::Send],
            chats: vec![b64url(b"agent scope fixture group id")],
            expires_at: end,
        };
        Self {
            sponsor,
            device,
            card,
        }
    }

    pub(super) fn scoped_to(mut self, group: &MlsGroup) -> Self {
        self.card.chats = vec![b64url(group.group_id().as_slice())];
        self
    }

    fn envelope(&self, end: u64) -> Vec<u8> {
        credential::build(
            &self.sponsor,
            &self.device.verifying_key(),
            Kind::Agent,
            Some(end),
        )
    }

    fn sign(&self) -> Vec<u8> {
        agent_card::sign(&self.sponsor, &self.card).unwrap()
    }

    pub(super) fn client(&self) -> Mls {
        Mls::for_agent(
            &self.device,
            self.envelope(self.card.expires_at),
            &self.sign(),
            vec![],
        )
        .unwrap()
    }

    pub(super) fn add(&self, host: &Mls, agent: &Mls) -> Change {
        let (bytes, _) = agent.key_package(false).unwrap();
        let card = self.sign();
        let package = host
            .claimed_agent_package(
                &bytes,
                self.sponsor.verifying_key().as_bytes(),
                self.device.verifying_key().as_bytes(),
                &card,
            )
            .unwrap();
        Change {
            adds: vec![(package, key_package_ref(&bytes, "cell.test"))],
            agent_cards: vec![card],
            ..Default::default()
        }
    }
}

fn assert_private(wire: &[u8], card: &AgentCard, signed: &[u8]) {
    for marker in [
        card.label.as_bytes(),
        card.host.as_bytes(),
        card.chats[0].as_bytes(),
        signed,
        &signed[signed.len() - 64..],
    ] {
        assert!(!wire.windows(marker.len()).any(|part| part == marker));
    }
}

#[test]
fn public_agent_package_contains_only_public_credential_and_capabilities() {
    let host = Mls::new(&key(1), &key(2), vec![]).unwrap();
    let fixture = AgentFixture::new(3, 4, u64::MAX - 1);
    let agent = fixture.client();
    let (bytes, _) = agent.key_package(false).unwrap();
    let sponsor = fixture.sponsor.verifying_key().to_bytes();
    let subject = fixture.device.verifying_key().to_bytes();
    let signed = fixture.sign();
    let package = host
        .claimed_agent_package(&bytes, &sponsor, &subject, &signed)
        .unwrap();
    let leaf = package.leaf_node();
    assert_eq!(
        leaf.credential().serialized_content(),
        fixture.envelope(u64::MAX - 1)
    );
    assert_eq!(leaf.signature_key().as_slice(), &subject);
    assert_eq!(leaf.extensions().iter().count(), 0);
    assert_eq!(package.extensions().iter().count(), 0);
    assert!(
        leaf.capabilities()
            .extensions()
            .contains(&ExtensionType::Unknown(AGENT_CONTEXT))
    );
    assert_private(&bytes, &fixture.card, &signed);

    let wrong_sponsor = AgentFixture::new(5, 4, u64::MAX - 1).sign();
    let wrong_subject = AgentFixture::new(3, 6, u64::MAX - 1).sign();
    let beyond_envelope = AgentFixture::new(3, 4, u64::MAX).sign();
    let expired = AgentFixture::new(3, 4, 1).sign();
    let mut tampered = signed.clone();
    *tampered.last_mut().unwrap() ^= 1;
    for card in [
        wrong_sponsor,
        wrong_subject,
        beyond_envelope,
        expired,
        tampered,
    ] {
        assert!(matches!(
            host.claimed_agent_package(&bytes, &sponsor, &subject, &card),
            Err(MlsError::Leaf)
        ));
    }
    for (sponsor, subject) in [([0; 32], subject), (sponsor, [0; 32])] {
        assert!(matches!(
            host.claimed_agent_package(&bytes, &sponsor, &subject, &signed),
            Err(MlsError::Leaf)
        ));
    }
}

fn room(host: &Mls) -> MlsGroup {
    host.create_group(
        Some(&GroupState::new("Room", &host.identity, 3)),
        "creator@cell.test",
    )
    .unwrap()
}

fn assert_card(group: &MlsGroup, card: &AgentCard, signed: &[u8]) {
    let context = group.extensions().unknown(AGENT_CONTEXT).unwrap();
    assert!(context.0.windows(signed.len()).any(|part| part == signed));
    assert!(requires_card_support(group));
    assert_eq!(
        cards_of(group).unwrap().collect::<Vec<_>>(),
        [(card.clone(), signed.to_vec())]
    );
}

fn requires_card_support(group: &MlsGroup) -> bool {
    group
        .extensions()
        .required_capabilities()
        .unwrap()
        .extension_types()
        .contains(&ExtensionType::Unknown(AGENT_CONTEXT))
}

#[test]
fn an_agent_add_delivers_the_exact_signed_card_only_inside_mls() {
    let host = Mls::new(&key(1), &key(2), vec![]).unwrap();
    let peer = Mls::new(&key(5), &key(6), vec![]).unwrap();
    let joiner = Mls::new(&key(7), &key(8), vec![]).unwrap();
    let mut group = room(&host);
    let fixture = AgentFixture::new(1, 4, u64::MAX).scoped_to(&group);
    let agent = fixture.client();
    let (mut peer_group, _, _) = peer.join(&welcome(&host, &mut group, &peer), None).unwrap();
    let before = group.epoch();
    assert!(group.extensions().unknown(AGENT_CONTEXT).is_none());
    assert!(!requires_card_support(&group));

    let mut change = fixture.add(&host, &agent);
    let signed = change.agent_cards.pop().unwrap();
    assert!(matches!(
        host.commit(&mut group, &change),
        Err(MlsError::Leaf)
    ));
    assert!(group.pending_commit().is_none());
    assert_eq!(group.epoch(), before);
    assert_eq!(group.members().count(), 2);

    let (package, _) = joiner.key_package(false).unwrap();
    change.adds.push((
        host.claimed_person_package(&package, &joiner.identity)
            .unwrap(),
        key_package_ref(&package, "cell.test"),
    ));
    change.agent_cards.push(signed.clone());
    let added = host.commit(&mut group, &change).unwrap();
    let welcome = added.welcome.unwrap();
    assert_private(&added.commit, &fixture.card, &signed);
    assert_private(&welcome, &fixture.card, &signed);
    host.merge(&mut group).unwrap();
    assert!(matches!(
        peer.process(&mut peer_group, &added.commit),
        Ok(Processed::Commit { evidence, .. })
            if evidence.added.contains(fixture.device.verifying_key().as_bytes())
    ));
    let (joined, _, _) = joiner.join(&welcome, None).unwrap();
    let (agent_group, _, _) = agent.join(&welcome, None).unwrap();
    for group in [&group, &peer_group, &joined, &agent_group] {
        assert_card(group, &fixture.card, &signed);
        assert_eq!(group.epoch().as_u64(), before.as_u64() + 1);
        assert_eq!(group.members().count(), 4);
    }
}

#[test]
fn renewal_updates_credential_and_card_together_without_rewriting_history() {
    let host = Mls::new(&key(1), &key(2), vec![]).unwrap();
    let old_end = u64::MAX - 1;
    let mut group = room(&host);
    let mut fixture = AgentFixture::new(1, 4, old_end).scoped_to(&group);
    let mut agent = fixture.client();
    let add = host
        .commit(&mut group, &fixture.add(&host, &agent))
        .unwrap();
    host.merge(&mut group).unwrap();
    let (mut agent_group, _, _) = agent.join(&add.welcome.unwrap(), None).unwrap();
    let before = group.epoch();
    let old_card = fixture.card.clone();
    let old_signed = fixture.sign();
    let delayed = agent.encrypt(&mut agent_group, b"before renewal").unwrap();

    fixture.card.expires_at = u64::MAX;
    let envelope = fixture.envelope(u64::MAX);
    let signed = fixture.sign();
    agent
        .check_agent_renewal(&envelope, &signed, &old_signed)
        .unwrap();
    agent.install_agent_credential(envelope.clone());
    let change = agent
        .agent_renewal_change(&agent_group, &signed)
        .unwrap()
        .unwrap();
    let renewal = change.renewal.clone();
    let unrelated = AgentFixture::new(5, 4, u64::MAX).sign();
    fixture.card.ai.name = "Undisclosed replacement model".into();
    let changed_ai = fixture.sign();
    fixture.card.ai = old_card.ai.clone();
    for card in [changed_ai, unrelated] {
        assert!(matches!(
            agent.commit(
                &mut agent_group,
                &Change {
                    agent_cards: vec![card],
                    renewal: renewal.clone(),
                    ..Default::default()
                }
            ),
            Err(MlsError::Leaf)
        ));
        assert!(agent_group.pending_commit().is_none());
        assert_eq!(agent_group.epoch(), before);
        assert_card(&agent_group, &old_card, &old_signed);
    }

    let commit = agent.commit(&mut agent_group, &change).unwrap();
    assert!(commit.welcome.is_none());
    assert_private(&commit.commit, &fixture.card, &signed);
    agent.merge(&mut agent_group).unwrap();
    assert!(
        agent
            .agent_renewal_change(&agent_group, &signed)
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        host.process(&mut group, &commit.commit),
        Ok(Processed::Commit { evidence, .. }) if evidence.added.is_empty() && evidence.removed.is_empty()
    ));
    let subject = fixture.device.verifying_key().to_bytes();
    for group in [&group, &agent_group] {
        assert_eq!(group.epoch().as_u64(), before.as_u64() + 1);
        assert_card(group, &fixture.card, &signed);
        let member = group
            .members()
            .find(|member| member.signature_key == subject)
            .unwrap();
        assert_eq!(member.credential.serialized_content(), envelope);
    }
    assert!(matches!(
        host.process(&mut group, &delayed),
        Ok(Processed::Application { sender, epoch, kind: Kind::Agent, may_post: false, bytes, .. })
            if sender == subject && epoch == before.as_u64() && bytes == b"before renewal"
    ));
    let current = agent.encrypt(&mut agent_group, b"after renewal").unwrap();
    assert!(matches!(
        host.process_at(&mut group, &current, old_end, None),
        Ok(Processed::Application { sender, epoch, kind: Kind::Agent, bytes, .. })
            if sender == subject && epoch == before.as_u64() + 1 && bytes == b"after renewal"
    ));
}

#[test]
fn an_old_participant_must_update_before_an_agent_can_join() {
    let host = Mls::new(&key(1), &key(2), vec![]).unwrap();
    let old = Mls::new(&key(5), &key(6), vec![]).unwrap();
    let supported = [
        ExtensionType::Unknown(ext::GROUP_STATE),
        ExtensionType::Unknown(ext::LEAF_REFS),
    ];
    let old_package = KeyPackage::builder()
        .leaf_node_capabilities(Capabilities::new(
            None,
            Some(&[SUITE]),
            Some(&supported),
            None,
            Some(&[CredentialType::Basic]),
        ))
        .build(SUITE, old.provider(), &old.signer, old.credential.clone())
        .unwrap();
    let wire = old_package.key_package().tls_serialize_detached().unwrap();
    let mut group = room(&host);
    host.commit(
        &mut group,
        &Change {
            adds: vec![(
                host.claimed_person_package(&wire, &old.identity).unwrap(),
                key_package_ref(&wire, "cell.test"),
            )],
            ..Default::default()
        },
    )
    .unwrap();
    host.merge(&mut group).unwrap();
    let fixture = AgentFixture::new(1, 4, u64::MAX).scoped_to(&group);
    assert!(matches!(
        host.commit(&mut group, &fixture.add(&host, &fixture.client())),
        Err(MlsError::Outdated)
    ));
    assert_eq!(group.members().count(), 2);
    assert!(group.pending_commit().is_none());
}

#[test]
fn a_public_person_package_cannot_carry_a_legacy_card_extension() {
    let host = Mls::new(&key(1), &key(2), vec![]).unwrap();
    let peer = Mls::new(&key(5), &key(6), vec![]).unwrap();
    let advertised = [
        ExtensionType::Unknown(ext::GROUP_STATE),
        ExtensionType::Unknown(ext::LEAF_REFS),
        ExtensionType::Unknown(0xF1A2),
    ];
    let pkg = KeyPackage::builder()
        .leaf_node_capabilities(Capabilities::new(
            None,
            Some(&[SUITE]),
            Some(&advertised),
            None,
            Some(&[CredentialType::Basic]),
        ))
        .leaf_node_extensions(
            Extensions::single(Extension::Unknown(0xF1A2, UnknownExtension(vec![1]))).unwrap(),
        )
        .build(
            SUITE,
            peer.provider(),
            &peer.signer,
            peer.credential.clone(),
        )
        .unwrap();
    let wire = pkg.key_package().tls_serialize_detached().unwrap();
    assert!(matches!(
        host.claimed_person_package(&wire, &peer.identity),
        Err(MlsError::Leaf)
    ));
}
