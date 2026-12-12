//! Pairing possession, challenge order and sealed reply budget (docs/guidelines/agents.md A3, A5).
#![allow(clippy::unwrap_used)]

use super::*;
use crate::agent_card::{AiLine, Role};
use crate::pake::{host_start, sponsor_answer};

const ID: &str = "window@cell.example";
const OTHER_ID: &str = "other@cell.example";
const UNTIL: &str = "2026-12-31";
const EXPIRES: u64 = 1_798_675_200;
const NOW: u64 = EXPIRES - 60;

fn exchange() -> (HostStart, PakeSession, Vec<u8>) {
    let (start, hello) = host_start("7730").unwrap();
    let (sponsor, answer) = sponsor_answer(&hello, "7730").unwrap();
    (start, sponsor, answer)
}

fn metadata() -> HostMetadata {
    HostMetadata {
        label: "  Deploy\u{202e}bot\t ".into(),
        machine: " studio  mac ".into(),
        os: "macOS".into(),
        ai: Some(HostAi {
            name: " Claude ".into(),
            vendor: " Anthropic ".into(),
        }),
        asserted_url: Some("https://client.example/metadata".into()),
    }
}

#[test]
fn wrong_sponsor_confirmation_cannot_produce_details() {
    let (start, hello) = host_start("7730").unwrap();
    let (_, answer) = sponsor_answer(&hello, "7731").unwrap();
    let signer = SigningKey::from_bytes(&[1; 32]);
    assert_eq!(
        seal_details(start, &answer, ID, &signer, metadata()).err(),
        Some(PayloadError::Pake(PakeError::Confirm))
    );
}

#[test]
fn bad_ta_is_reported_before_a_broken_seal() {
    let (start, sponsor, answer) = exchange();
    let signer = SigningKey::from_bytes(&[1; 32]);
    let (_, mut details) = seal_details(start, &answer, ID, &signer, metadata()).unwrap();
    let opened = open_details(&sponsor, ID, &details).unwrap();
    assert_eq!(opened.agent_key, signer.verifying_key().to_bytes());
    assert_eq!(opened.metadata.label, "Deploybot");
    assert_eq!(opened.metadata.machine, "studio mac");
    assert_eq!(opened.metadata.ai.unwrap().name, "Claude");
    assert_eq!(
        opened.metadata.asserted_url.as_deref(),
        Some("https://client.example/metadata")
    );

    details.truncate(1 + HOST_TAG_BYTES);
    assert_eq!(
        open_details(&sponsor, ID, &details).err(),
        Some(PayloadError::Pake(PakeError::Seal))
    );
    details[HOST_TAG_BYTES] ^= 1;
    assert_eq!(
        open_details(&sponsor, ID, &details).err(),
        Some(PayloadError::Pake(PakeError::Confirm))
    );
    assert_eq!(
        open_details(&sponsor, ID, &details[..HOST_TAG_BYTES]).err(),
        Some(PayloadError::Format)
    );
}

fn sealed_details(
    session: &PakeSession,
    aad_id: &str,
    signature: &Signature,
    json: &[u8],
) -> Vec<u8> {
    let mut plaintext = json.to_vec();
    plaintext.extend_from_slice(&signature.to_bytes());
    let mut wire = vec![VERSION];
    wire.extend_from_slice(&session.host_tag());
    wire.extend_from_slice(&session.seal(Seal::Details, aad_id, &plaintext).unwrap());
    wire
}

#[test]
fn exact_host_signature_binds_subject_metadata_and_pairing_id() {
    let (start, sponsor, answer) = exchange();
    let host = host_finish(start, &answer).unwrap();
    let subject = SigningKey::from_bytes(&[1; 32]);
    let other = SigningKey::from_bytes(&[2; 32]);
    // Noncanonical spacing is intentional: the verifier must check the
    // received bytes, even though the metadata means the same thing.
    let json = format!(
        r#"{{ "agent_key" : "{}", "label":"Deploybot", "machine":"studio", "os":"macOS", "ai":null, "proven_url":null }}"#,
        b64url(subject.verifying_key().as_bytes())
    );
    let mut signed = details_signing_prefix(ID, json.len());
    signed.extend_from_slice(json.as_bytes());
    let own = subject.sign(&signed);
    let valid = sealed_details(&host, ID, &own, json.as_bytes());
    assert_eq!(
        open_details(&sponsor, ID, &valid).unwrap().agent_key,
        subject.verifying_key().to_bytes()
    );
    let changed = json.replace("Deploybot", "Different bot");
    let bad = [
        (
            ID,
            sealed_details(&host, ID, &other.sign(&signed), json.as_bytes()),
        ),
        (ID, sealed_details(&host, ID, &own, changed.as_bytes())),
        // The outside seal is valid under the copied id. Reject the inner
        // signature independently of the PAKE's associated data.
        (
            OTHER_ID,
            sealed_details(&host, OTHER_ID, &own, json.as_bytes()),
        ),
    ];
    for (id, wire) in bad {
        assert_eq!(
            open_details(&sponsor, id, &wire).err(),
            Some(PayloadError::Signature)
        );
    }
}

fn card_for(sponsor: &SigningKey, subject: &VerifyingKey, count: usize) -> AgentCard {
    AgentCard {
        v: 1,
        agent_key: b64url(subject.as_bytes()),
        sponsor: b64url(sponsor.verifying_key().as_bytes()),
        label: "Deploybot".into(),
        host: "studio".into(),
        ai: AiLine {
            name: "Claude".into(),
            vendor: "Anthropic".into(),
            proven_url: None,
        },
        roles: vec![
            Role::Read,
            Role::Send,
            Role::React,
            Role::Ask,
            Role::SendFiles,
        ],
        chats: (0..count)
            .map(|n| b64url(n.to_string().as_bytes()))
            .collect(),
        expires_at: EXPIRES,
    }
}

#[test]
fn maximum_card_and_escaped_display_hints_fit_the_wire_budget() {
    let (start, sponsor, answer) = exchange();
    let host = host_finish(start, &answer).unwrap();
    let issuer = SigningKey::from_bytes(&[3; 32]);
    let subject = SigningKey::from_bytes(&[1; 32]).verifying_key();
    let credential = credential::build(&issuer, &subject, Kind::Agent, Some(EXPIRES));
    let mut card = card_for(&issuer, &subject, MAX_CHATS);
    // The card permits an opaque group id of variable width. Fill that
    // field with base64url bytes, then use the label for any last byte.
    let gap = MAX_CARD - agent_card::sign(&issuer, &card).unwrap().len();
    let old_width = card.chats[0].len();
    let padded = b64url(&vec![0x55; (old_width + gap) * 3 / 4]);
    let label_padding = old_width + gap - padded.len();
    card.label.push_str(&"x".repeat(label_padding));
    card.chats[0] = padded;
    let signed = agent_card::sign(&issuer, &card).unwrap();
    assert_eq!(signed.len(), MAX_CARD);

    let raw_names: Vec<String> = (0..MAX_CHATS)
        .map(|n| match n % 3 {
            0 => "\"".repeat(40),
            1 => "\\".repeat(40),
            _ => "🚀".repeat(40),
        })
        .collect();
    let wire = seal_reply(
        &sponsor,
        ID,
        &credential,
        &signed,
        &"🚀".repeat(65),
        &raw_names,
        UNTIL,
    )
    .unwrap();
    // Max card, 64 four-byte approver characters, all 16 JSON string contents
    // at 40 bytes, fixed envelope and date, punctuation, and 29 wire bytes.
    assert_eq!(wire.len(), 3974);
    let reply = open_reply(&host, ID, &wire, subject.as_bytes(), NOW).unwrap();
    assert_eq!(reply.card_bytes, signed);
    assert_eq!(reply.credential_bytes, credential);
    assert_eq!(reply.card, card);
    assert_eq!(reply.approved_on, "🚀".repeat(64));
    for (n, actual) in reply.chat_names.iter().enumerate() {
        let count = if n % 3 == 2 { 10 } else { 20 };
        assert_eq!(
            actual,
            &raw_names[n].chars().take(count).collect::<String>()
        );
        assert_eq!(
            serde_json::to_string(actual).unwrap().len() - 2,
            CHAT_NAME_BYTES
        );
    }

    let mut boundary_names = raw_names;
    let prefix = format!("{}abc", "\"\\".repeat(9));
    boundary_names[0] = format!("  {prefix}🚀more  ");
    let boundary = seal_reply(
        &sponsor,
        ID,
        &credential,
        &signed,
        "Jordan",
        &boundary_names,
        UNTIL,
    )
    .unwrap();
    let opened = open_reply(&host, ID, &boundary, subject.as_bytes(), NOW).unwrap();
    assert_eq!(opened.chat_names[0], prefix);
}

#[test]
fn reply_rejects_inexact_framing_and_unbound_or_expired_material() {
    let (start, sponsor, answer) = exchange();
    let host = host_finish(start, &answer).unwrap();
    let issuer = SigningKey::from_bytes(&[3; 32]);
    let subject = SigningKey::from_bytes(&[1; 32]).verifying_key();
    let other_issuer = SigningKey::from_bytes(&[4; 32]);
    let credential = credential::build(&issuer, &subject, Kind::Agent, Some(EXPIRES));
    let card = card_for(&issuer, &subject, 0);
    let valid_card = agent_card::sign(&issuer, &card).unwrap();
    let valid = seal_reply(&sponsor, ID, &credential, &valid_card, "Jordan", &[], UNTIL).unwrap();
    let different_subject = other_issuer.verifying_key();
    assert_eq!(
        open_reply(&host, ID, &valid, different_subject.as_bytes(), NOW).err(),
        Some(PayloadError::Binding)
    );
    assert_eq!(
        open_reply(&host, ID, &valid, subject.as_bytes(), EXPIRES).err(),
        Some(PayloadError::Binding)
    );

    let different_issuer =
        agent_card::sign(&other_issuer, &card_for(&other_issuer, &subject, 0)).unwrap();
    let mut different_end = card;
    different_end.expires_at += 1;
    let different_end = agent_card::sign(&issuer, &different_end).unwrap();
    for signed in [different_issuer, different_end] {
        let wire = seal_reply(&sponsor, ID, &credential, &signed, "Jordan", &[], UNTIL).unwrap();
        assert_eq!(
            open_reply(&host, ID, &wire, subject.as_bytes(), NOW).err(),
            Some(PayloadError::Binding)
        );
    }

    let mut json = sponsor.open(Seal::Reply, ID, &valid[1..]).unwrap();
    json.push(b' ');
    let mut wire = vec![VERSION];
    wire.extend_from_slice(&sponsor.seal(Seal::Reply, ID, &json).unwrap());
    assert_eq!(
        open_reply(&host, ID, &wire, subject.as_bytes(), NOW).err(),
        Some(PayloadError::Format)
    );
}
