//! Agent card wire and presentation boundaries (docs/guidelines/agents.md
//! A3, A5; docs/guidelines/envelopes.md E4; docs/guidelines/text.md T1, T3).

use super::*;
use crate::{codec::b64url, credential};

fn fixture() -> (SigningKey, AgentCard) {
    let sponsor = SigningKey::from_bytes(&[1; 32]);
    let agent = SigningKey::from_bytes(&[2; 32]);
    let card = AgentCard {
        v: 1,
        agent_key: b64url(agent.verifying_key().as_bytes()),
        sponsor: b64url(sponsor.verifying_key().as_bytes()),
        label: "Deploybot".into(),
        host: "jordan-mbp".into(),
        ai: AiLine {
            name: "Claude".into(),
            vendor: "Anthropic".into(),
            proven_url: None,
        },
        roles: vec![Role::Read, Role::SendFiles],
        chats: vec![b64url(&[3; 16])],
        expires_at: 1_798_675_200,
    };
    (sponsor, card)
}

fn json(card: &AgentCard) -> Result<Vec<u8>, CardError> {
    serde_json::to_vec(card).map_err(|_| CardError::Format)
}

fn wire(json: &[u8], signature: &[u8]) -> Result<Vec<u8>, CardError> {
    let mut bytes = vec![1];
    let len = u16::try_from(json.len()).map_err(|_| CardError::Length)?;
    bytes.extend_from_slice(&len.to_be_bytes());
    bytes.extend_from_slice(json);
    bytes.extend_from_slice(signature);
    Ok(bytes)
}

// Build the wire independently of public sign() so malformed fields still
// reach the reader with a correct signature.
fn signed_json(sponsor: &SigningKey, json: &[u8]) -> Result<Vec<u8>, CardError> {
    let message = [b"flare agent card v1\0".as_slice(), json].concat();
    wire(json, &sponsor.sign(&message).to_bytes())
}

#[test]
fn a_card_round_trips() -> Result<(), CardError> {
    let (sponsor, mut card) = fixture();
    card.label = "  Deploy\u{202e}\t bot ".into();
    card.host = "Jordan\u{200b}'s laptop\n".into();
    card.ai.name = " Claude\u{2066}".into();
    card.ai.vendor = "\u{0007}Anthropic ".into();
    card.ai.proven_url = Some("https://claude.ai/".into());

    let bytes = sign(&sponsor, &card)?;
    let parsed = verify(&bytes)?;
    assert_eq!(parsed, card);
    assert_eq!(parsed.shown_label(), "Deploy bot");
    assert_eq!(parsed.shown_host().as_deref(), Some("Jordan's laptop"));
    assert_eq!(parsed.ai.shown_name().as_deref(), Some("Claude"));
    assert_eq!(parsed.ai.shown_vendor().as_deref(), Some("Anthropic"));
    assert!(parsed.allows(Role::SendFiles));
    assert!(!parsed.allows(Role::Send));
    Ok(())
}

#[test]
fn exact_json_not_its_reserialization_is_authenticated() -> Result<(), CardError> {
    let (sponsor, card) = fixture();
    let pretty = serde_json::to_vec_pretty(&card).map_err(|_| CardError::Format)?;
    let bytes = signed_json(&sponsor, &pretty)?;
    assert_eq!(verify(&bytes)?, card);
    let signature = &bytes[bytes.len() - 64..];
    assert_eq!(
        verify(&wire(&json(&card)?, signature)?),
        Err(CardError::Signature)
    );

    let mut changed = card;
    changed.chats.clear();
    changed.roles.push(Role::Ask);
    changed.expires_at += 1;
    assert_eq!(
        verify(&wire(&json(&changed)?, signature)?),
        Err(CardError::Signature)
    );
    Ok(())
}

#[test]
fn one_changed_byte_fails() -> Result<(), CardError> {
    let (sponsor, card) = fixture();
    let bytes = sign(&sponsor, &card)?;
    let end = bytes.len() - 1;
    let label_at = bytes
        .windows(b"Deploybot".len())
        .position(|part| part == b"Deploybot")
        .ok_or(CardError::Format)?;
    for (index, error) in [
        (0, CardError::Format),
        (2, CardError::Length),
        (label_at, CardError::Signature),
        (end, CardError::Signature),
    ] {
        let mut altered = bytes.clone();
        altered[index] ^= 1;
        assert_eq!(verify(&altered), Err(error));
    }
    assert_eq!(verify(&bytes[..end]), Err(CardError::Length));
    Ok(())
}

#[test]
fn an_envelope_signature_is_not_a_card_signature() -> Result<(), CardError> {
    let (sponsor, card) = fixture();
    let agent = SigningKey::from_bytes(&[2; 32]);
    let envelope = credential::build(
        &sponsor,
        &agent.verifying_key(),
        credential::Kind::Agent,
        Some(card.expires_at),
    );
    let json = json(&card)?;
    let unprefixed = sponsor.sign(&json).to_bytes();
    for signature in [&envelope[envelope.len() - 64..], unprefixed.as_slice()] {
        assert_eq!(verify(&wire(&json, signature)?), Err(CardError::Signature));
    }
    Ok(())
}

#[test]
fn the_named_sponsor_must_sign() -> Result<(), CardError> {
    let (_, card) = fixture();
    let other = SigningKey::from_bytes(&[9; 32]);
    assert_eq!(sign(&other, &card), Err(CardError::Key));
    assert_eq!(
        verify(&signed_json(&other, &json(&card)?)?),
        Err(CardError::Signature)
    );
    Ok(())
}

fn rejects(sponsor: &SigningKey, card: &AgentCard, error: CardError) -> Result<(), CardError> {
    assert_eq!(sign(sponsor, card), Err(error));
    assert_eq!(verify(&signed_json(sponsor, &json(card)?)?), Err(error));
    Ok(())
}

#[test]
fn seventeen_chats_are_refused() -> Result<(), CardError> {
    let (sponsor, mut card) = fixture();
    card.chats = (0..16).map(|id| b64url(&[id])).collect();
    assert_eq!(verify(&sign(&sponsor, &card)?)?, card);
    card.chats.push(b64url(&[16]));
    rejects(&sponsor, &card, CardError::Length)
}

#[test]
fn the_whole_card_is_bounded() -> Result<(), CardError> {
    let (sponsor, mut card) = fixture();
    let len = sign(&sponsor, &card)?.len();
    card.label.push_str(&"x".repeat(MAX_CARD - len));
    let bytes = sign(&sponsor, &card)?;
    assert_eq!(bytes.len(), MAX_CARD);
    assert_eq!(verify(&bytes)?, card);
    card.label.push('x');
    rejects(&sponsor, &card, CardError::Length)
}

#[test]
fn fields_must_match_the_card_schema() -> Result<(), CardError> {
    let (sponsor, card) = fixture();
    for invalid_key in [b64url(&[0; 31]), format!("{}B", "A".repeat(42))] {
        let mut altered = card.clone();
        altered.agent_key = invalid_key;
        rejects(&sponsor, &altered, CardError::Key)?;
    }
    let mut altered = card.clone();
    altered.sponsor.push('=');
    rejects(&sponsor, &altered, CardError::Key)?;
    for invalid_chat in ["", "AA==", "AB"] {
        let mut altered = card.clone();
        altered.chats[0] = invalid_chat.into();
        rejects(&sponsor, &altered, CardError::Format)?;
    }
    for invalid_roles in [vec![], vec![Role::Read, Role::Read]] {
        let mut altered = card.clone();
        altered.roles = invalid_roles;
        rejects(&sponsor, &altered, CardError::Format)?;
    }
    let mut altered = card.clone();
    altered.v = 2;
    rejects(&sponsor, &altered, CardError::Format)?;
    altered = card;
    altered.expires_at = 0;
    rejects(&sponsor, &altered, CardError::Format)
}
