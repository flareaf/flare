//! First admission during a sponsor renewal still uses the package's exact
//! private card (docs/guidelines/agents.md A3; envelopes.md E4).

#![allow(clippy::unwrap_used)]

use ed25519_dalek::SigningKey;

use super::admission::agent_package;
use crate::agent_card::{self, AgentCard, AiLine, Role};
use crate::codec::b64url;
use crate::credential::{self, Kind};
use crate::mls::Mls;
use crate::store::agents::{AdmissionMaterial, State, StoredAgent};

fn material(sponsor: &SigningKey, agent: &SigningKey, expires_at: u64) -> AdmissionMaterial {
    let card = AgentCard {
        v: 1,
        agent_key: b64url(agent.verifying_key().as_bytes()),
        sponsor: b64url(sponsor.verifying_key().as_bytes()),
        label: "Deploybot".into(),
        host: "Workstation".into(),
        ai: AiLine {
            name: "Model".into(),
            vendor: "Vendor".into(),
            proven_url: None,
        },
        roles: vec![Role::Read],
        chats: Vec::new(),
        expires_at,
    };
    AdmissionMaterial {
        card: agent_card::sign(sponsor, &card).unwrap(),
        envelope: credential::build(
            sponsor,
            &agent.verifying_key(),
            Kind::Agent,
            Some(expires_at),
        ),
    }
}

fn public_package(key: &SigningKey, material: &AdmissionMaterial) -> Vec<u8> {
    Mls::for_agent(key, material.envelope.clone(), &material.card, Vec::new())
        .unwrap()
        .key_package(false)
        .unwrap()
        .0
}

#[test]
fn pre_join_renewal_keeps_the_initial_pair_without_cross_pairing() {
    let sponsor = SigningKey::from_bytes(&[1; 32]);
    let agent = SigningKey::from_bytes(&[2; 32]);
    let identity = sponsor.verifying_key().to_bytes();
    let mls = Mls::new(&sponsor, &SigningKey::from_bytes(&[3; 32]), Vec::new()).unwrap();
    let initial = material(&sponsor, &agent, u64::MAX - 2);
    let renewed = material(&sponsor, &agent, u64::MAX - 1);
    let first = public_package(&agent, &initial);
    let latest = public_package(&agent, &renewed);
    let mut row = StoredAgent {
        id: "bot@cell.test".into(),
        key: agent.verifying_key().to_bytes(),
        label: "Deploybot".into(),
        card: Some(renewed.card.clone()),
        envelope: Some(renewed.envelope.clone()),
        chat_id: None,
        state: State::Joining,
        needs_renewal: true,
        expires_at: u64::MAX - 1,
        last_seen_at: None,
        approved_on: "Phone".into(),
        tried_at: None,
        created_at: 1,
    };
    let choose = |row: &StoredAgent, public: &[u8]| {
        agent_package(&mls, &identity, row, Some(&initial), public).map(|(_, card)| card.to_vec())
    };
    assert_eq!(choose(&row, &first), Some(initial.card.clone()));
    assert_eq!(choose(&row, &latest), Some(renewed.card));

    // The younger public envelope can satisfy the older card's expiry,
    // but that does not make it one of the exact locally approved pairs.
    row.envelope = Some(initial.envelope.clone());
    assert!(choose(&row, &latest).is_none());
}
