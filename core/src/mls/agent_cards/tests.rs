//! Agent card transport and credential binding (docs/guidelines/agents.md
//! A3, A5; docs/guidelines/envelopes.md E4).

#![allow(clippy::expect_used)]

use ed25519_dalek::SigningKey;

use super::*;
use crate::agent_card::{AiLine, Role};
use crate::codec::b64url;

fn fixture(subject: [u8; 32]) -> (Leaf, AgentCard, Vec<u8>) {
    let sponsor = SigningKey::from_bytes(&[1; 32]);
    let leaf = Leaf {
        identity: sponsor.verifying_key().to_bytes(),
        subject_key: subject,
        kind: Kind::Agent,
        not_after: Some(1000),
    };
    let card = AgentCard {
        v: 1,
        agent_key: b64url(&subject),
        sponsor: b64url(&leaf.identity),
        label: "Deploybot".into(),
        host: "laptop".into(),
        ai: AiLine {
            name: "Claude".into(),
            vendor: "Anthropic".into(),
            proven_url: None,
        },
        roles: vec![Role::Read],
        chats: vec![b64url(&[3; 16])],
        expires_at: 900,
    };
    let bytes = agent_card::sign(&sponsor, &card).expect("sign fixture");
    (leaf, card, bytes)
}

fn extensions(bytes: Vec<u8>) -> Extensions<GroupContext> {
    Extensions::from_vec(vec![Extension::Unknown(CONTEXT, UnknownExtension(bytes))])
        .expect("group context extension")
}

fn wire(records: &[([u8; 32], &[u8])]) -> Vec<u8> {
    let mut bytes = vec![1];
    for (subject, record) in records {
        let len = u16::try_from(record.len()).expect("fixture record length");
        bytes.extend_from_slice(subject);
        bytes.extend_from_slice(&len.to_be_bytes());
        bytes.extend_from_slice(record);
    }
    bytes
}

#[test]
fn signed_cards_use_raw_key_order_and_exact_wire_bytes() {
    // URL-safe base64 sorts the second key's text before the first.
    let (first_leaf, first_card, first) = fixture([1; 32]);
    let (second_leaf, second_card, second) = fixture([208; 32]);
    let mut cards = Cards::read(&Extensions::from_vec(vec![]).expect("empty context"))
        .expect("absent registry");
    assert!(cards.extension().expect("encode absent").is_none());
    cards.insert(second.clone()).expect("insert second card");
    cards.insert(first.clone()).expect("insert first card");
    assert!(cards.insert(first.clone()).is_err());

    let extension = cards.extension().expect("encode cards").expect("registry");
    let encoded = Extensions::from_vec(vec![extension]).expect("context");
    assert_eq!(
        encoded.unknown(CONTEXT).expect("agent registry").0,
        wire(&[
            (first_leaf.subject_key, &first),
            (second_leaf.subject_key, &second),
        ])
    );
    let mut decoded = Cards::read(&encoded).expect("decode cards");
    assert!(decoded.records().eq([
        (
            &first_leaf.subject_key,
            &Record {
                card: first_card,
                bytes: first,
            },
        ),
        (
            &second_leaf.subject_key,
            &Record {
                card: second_card,
                bytes: second,
            },
        ),
    ]));
    decoded.remove(&first_leaf.subject_key);
    assert!(decoded.get(&first_leaf.subject_key).is_none());
    decoded.remove(&second_leaf.subject_key);
    assert!(decoded.extension().expect("encode removed").is_none());
}

#[test]
fn malformed_or_unauthenticated_registries_are_refused() {
    let (first_leaf, _, first) = fixture([1; 32]);
    let (second_leaf, _, second) = fixture([2; 32]);
    let first = (first_leaf.subject_key, first.as_slice());
    let second = (second_leaf.subject_key, second.as_slice());
    let mut trailing = wire(&[first, second]);
    trailing.push(0);
    let mut truncated = wire(&[first, second]);
    truncated.pop();
    let mut unknown = wire(&[first, second]);
    unknown[0] += 1;
    let mut tampered = second.1.to_vec();
    *tampered.last_mut().expect("signature byte") ^= 1;
    assert!(Cards::default().insert(tampered.clone()).is_err());
    for invalid in [
        vec![],
        vec![1],
        unknown,
        trailing,
        truncated,
        wire(&[first, first]),
        wire(&[second, first]),
        wire(&[first, (second.0, &tampered)]),
        wire(&[first, (second.0, &[])]),
        wire(&[(first.0, &vec![0; agent_card::MAX_CARD + 1])]),
    ] {
        assert!(Cards::read(&extensions(invalid)).is_err());
    }
}

#[test]
fn registry_rejects_a_signed_card_under_a_different_subject() {
    let (_, _, signed) = fixture([2; 32]);
    let wrong_subject = [1; 32];
    let context = extensions(wire(&[(wrong_subject, &signed)]));
    assert!(Cards::read(&context).is_err());
    assert!(card_for(&context, &wrong_subject).is_err());
}

#[test]
fn lookup_only_authenticates_the_requested_card() {
    let (target, card, signed) = fixture([3; 32]);
    // Undecodable bodies isolate lookup from epoch admission, which would
    // reject these bodies. Their framing is intact so lookup can skip them.
    let context = extensions(wire(&[
        ([1; 32], &[0xff]),
        (target.subject_key, &signed),
        ([5; 32], &[0xff]),
    ]));
    assert_eq!(
        card_for(&context, &target.subject_key).expect("matching valid card"),
        Some(card)
    );
    for subject in [[0; 32], [2; 32], [4; 32], [6; 32]] {
        assert_eq!(card_for(&context, &subject).expect("absent subject"), None);
    }
    assert!(card_for(&context, &[1; 32]).is_err());
    assert!(card_for(&context, &[5; 32]).is_err());

    let absent = Extensions::from_vec(vec![]).expect("absent registry");
    assert_eq!(card_for(&absent, &[1; 32]).expect("empty context"), None);
}

#[test]
fn lookup_checks_framing_before_skipping() {
    let mut truncated = wire(&[([1; 32], &[0xff])]);
    truncated.pop();
    assert!(card_for(&extensions(truncated), &[2; 32]).is_err());
    assert!(card_for(&extensions(vec![1; 33]), &[2; 32]).is_err());
}

#[test]
fn registry_encoding_stays_inside_its_byte_budget() {
    let (_, card, _) = fixture([1; 32]);
    // Isolate the serialization budget with synthetic record bodies so the
    // boundary does not need hundreds of signatures.
    let mut cards = Cards::default();
    let frame_len = 2048;
    for i in 0..MAX_BYTES / frame_len {
        let mut key = [0; 32];
        key[..8].copy_from_slice(&(i as u64).to_be_bytes());
        let version_bytes = if i == 0 { 1 } else { 0 };
        cards.0.insert(
            key,
            Record {
                card: card.clone(),
                bytes: vec![0; frame_len - FRAME_HEADER_BYTES - version_bytes],
            },
        );
    }
    let extension = cards
        .extension()
        .expect("exact budget fits")
        .expect("registry");
    let encoded = Extensions::<GroupContext>::from_vec(vec![extension]).expect("context");
    let mut bytes = encoded.unknown(CONTEXT).expect("agent registry").0.clone();
    assert_eq!(bytes.len(), MAX_BYTES);
    cards
        .0
        .get_mut(&[0; 32])
        .expect("first record")
        .bytes
        .push(0);
    assert!(cards.extension().is_err());
    bytes.push(0);
    assert!(Cards::read(&extensions(bytes)).is_err());
}

#[test]
fn card_must_bind_kind_subject_sponsor_and_expiry_to_leaf() {
    let (leaf, _, bytes) = fixture([1; 32]);
    let card = agent_card::verify(&bytes).expect("signed card");
    assert!(check_bound(&leaf, &card, Some(899)).is_ok());
    let exact = Leaf {
        not_after: Some(card.expires_at),
        ..leaf
    };
    assert!(check_bound(&exact, &card, Some(899)).is_ok());
    assert!(check_bound(&leaf, &card, None).is_ok());
    assert!(check_bound(&leaf, &card, Some(900)).is_err());
    for invalid in [
        Leaf {
            kind: Kind::Device,
            ..leaf
        },
        Leaf {
            subject_key: [2; 32],
            ..leaf
        },
        Leaf {
            identity: [3; 32],
            ..leaf
        },
        Leaf {
            not_after: None,
            ..leaf
        },
        Leaf {
            not_after: Some(899),
            ..leaf
        },
    ] {
        assert!(check_bound(&invalid, &card, None).is_err());
    }
}
