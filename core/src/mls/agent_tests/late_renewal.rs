//! Expired agent leaves can renew, not send ordinary traffic (agents.md A3;
//! envelopes.md E4).

use super::*;

#[test]
fn an_expired_card_or_envelope_allows_only_the_exact_renewal() {
    for now in [u64::MAX - 2, u64::MAX - 1] {
        let host = Mls::new(&key(1), &key(2), vec![]).unwrap();
        let mut group = room(&host);
        let mut fixture = AgentFixture::new(1, 4, u64::MAX - 2).scoped_to(&group);
        let old_signed = fixture.sign();
        let mut agent = Mls::restore_agent(
            &fixture.device,
            fixture.envelope(u64::MAX - 1),
            &old_signed,
            vec![],
        )
        .unwrap();
        let added = host
            .commit(&mut group, &fixture.add(&host, &agent))
            .unwrap();
        host.merge(&mut group).unwrap();
        let (mut agent_group, _, _) = agent.join(&added.welcome.unwrap(), None).unwrap();
        let before = group.epoch();
        let ordinary = agent
            .encrypt(&mut agent_group, b"ordinary traffic")
            .unwrap();
        assert!(matches!(
            host.process_at(&mut group, &ordinary, now, None),
            Err(MlsError::Leaf)
        ));
        let ordinary_commit = agent.commit(&mut agent_group, &Change::default()).unwrap();
        assert!(matches!(
            host.process_at(&mut group, &ordinary_commit.commit, now, None),
            Err(MlsError::Leaf)
        ));
        assert_eq!(group.epoch(), before);
        agent_group.clear_pending_commit(agent.storage()).unwrap();

        fixture.card.expires_at = u64::MAX;
        let card = fixture.sign();
        let envelope = fixture.envelope(u64::MAX);
        agent
            .check_agent_renewal(&envelope, &card, &old_signed)
            .unwrap();
        agent.install_agent_credential(envelope);
        let change = agent
            .agent_renewal_change(&agent_group, &card)
            .unwrap()
            .unwrap();
        let renewal = agent.commit(&mut agent_group, &change).unwrap();
        assert!(matches!(
            host.process_at(&mut group, &renewal.commit, now, None),
            Ok(Processed::Commit { evidence, .. }) if evidence.added.is_empty() && evidence.removed.is_empty()
        ));
        assert_eq!(group.epoch().as_u64(), before.as_u64() + 1);
        assert_card(&group, &fixture.card, &card);
    }
}

#[test]
fn restore_accepts_an_expired_but_authentic_agent_not_a_changed_identity_or_scope() {
    let mut fixture = AgentFixture::new(1, 4, 1);
    let envelope = fixture.envelope(1);
    let previous = fixture.sign();
    assert!(matches!(
        Mls::for_agent(&fixture.device, envelope.clone(), &previous, vec![]),
        Err(MlsError::Leaf)
    ));
    let mut invalid = envelope.clone();
    *invalid.last_mut().unwrap() ^= 1;
    assert!(matches!(
        Mls::restore_agent(&fixture.device, invalid, &previous, vec![]),
        Err(MlsError::Leaf)
    ));
    let restored = Mls::restore_agent(&fixture.device, envelope, &previous, vec![]).unwrap();
    fixture.card.expires_at = u64::MAX;
    let envelope = fixture.envelope(u64::MAX);
    restored
        .check_agent_renewal(&envelope, &fixture.sign(), &previous)
        .unwrap();

    let original = fixture.card.clone();
    for change in [
        (|card: &mut AgentCard| card.label.push('!')) as fn(&mut AgentCard),
        |card| card.host.push('!'),
        |card| card.ai.vendor.push('!'),
        |card| card.roles.push(Role::React),
        |card| card.chats.clear(),
    ] {
        fixture.card = original.clone();
        change(&mut fixture.card);
        assert_eq!(
            restored.check_agent_renewal(&envelope, &fixture.sign(), &previous),
            Err(MlsError::Leaf)
        );
    }
}
