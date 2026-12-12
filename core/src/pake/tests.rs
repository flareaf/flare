//! Agent pairing confirmation and authenticated seal tests (docs/guidelines/agents.md A5).

#![allow(clippy::unwrap_used)]

use super::*;

const CODE: &str = "0730";
const PAIRING: &str = "pairing-a";

fn confirmed_exchange() -> (PakeSession, PakeSession) {
    let (start, hello) = host_start(CODE).unwrap();
    let (sponsor, answer) = sponsor_answer(&hello, CODE).unwrap();
    let host = host_finish(start, &answer).unwrap();
    sponsor.check_host(&host.host_tag()).unwrap();
    (host, sponsor)
}

#[test]
fn the_same_code_confirms_check_words_and_seals_both_directions() {
    let (host, sponsor) = confirmed_exchange();
    assert_eq!(host.check_words(), sponsor.check_words());
    for word in host.check_words() {
        assert!(WORDS.binary_search(&word).is_ok());
    }

    let details = host.seal(Seal::Details, PAIRING, b"agent details").unwrap();
    assert_eq!(
        sponsor.open(Seal::Details, PAIRING, &details).unwrap(),
        b"agent details"
    );
    let reply = sponsor
        .seal(Seal::Reply, PAIRING, b"signed approval")
        .unwrap();
    assert_eq!(
        host.open(Seal::Reply, PAIRING, &reply).unwrap(),
        b"signed approval"
    );
}

#[test]
fn a_wrong_code_cannot_produce_a_confirmed_host_session() {
    let (start, hello) = host_start(CODE).unwrap();
    let (_, answer) = sponsor_answer(&hello, "0731").unwrap();
    assert!(matches!(
        host_finish(start, &answer),
        Err(PakeError::Confirm)
    ));
}

#[test]
fn the_two_confirmation_tags_cannot_be_swapped() {
    let (start, hello) = host_start(CODE).unwrap();
    let (sponsor, mut answer) = sponsor_answer(&hello, CODE).unwrap();
    let tag_at = 1 + SHARE_BYTES;
    assert_eq!(
        sponsor.check_host(&answer[tag_at..]),
        Err(PakeError::Confirm)
    );
    assert_eq!(
        sponsor.check_host(&sponsor.host_tag()[..CONFIRM_BYTES - 1]),
        Err(PakeError::Confirm)
    );
    answer[tag_at..].copy_from_slice(&sponsor.host_tag());
    assert!(matches!(
        host_finish(start, &answer),
        Err(PakeError::Confirm)
    ));
}

#[test]
fn invalid_and_identity_peer_shares_are_refused_in_both_roles() {
    for share in [[0; SHARE_BYTES], [0xff; SHARE_BYTES]] {
        let (start, mut hello) = host_start(CODE).unwrap();
        let (_, mut answer) = sponsor_answer(&hello, CODE).unwrap();
        hello[1 + SID_BYTES..].copy_from_slice(&share);
        assert!(matches!(
            sponsor_answer(&hello, CODE),
            Err(PakeError::Identity)
        ));
        answer[1..1 + SHARE_BYTES].copy_from_slice(&share);
        assert!(matches!(
            host_finish(start, &answer),
            Err(PakeError::Identity)
        ));
    }
}

#[test]
fn only_four_ascii_digits_are_accepted_by_either_role() {
    let (_, hello) = host_start(CODE).unwrap();
    for password in ["730", "07730", "07a0", "77٣", "７７３０"] {
        assert!(matches!(host_start(password), Err(PakeError::Password)));
        assert!(matches!(
            sponsor_answer(&hello, password),
            Err(PakeError::Password)
        ));
    }
}

#[test]
fn malformed_flights_are_rejected_before_the_exchange() {
    let (first, mut hello) = host_start(CODE).unwrap();
    let (_, mut answer) = sponsor_answer(&hello, CODE).unwrap();
    assert!(matches!(
        sponsor_answer(&hello[..hello.len() - 1], CODE),
        Err(PakeError::Format)
    ));
    assert!(matches!(
        host_finish(first, &answer[..answer.len() - 1]),
        Err(PakeError::Format)
    ));

    let (second, _) = host_start(CODE).unwrap();
    hello[0] = VERSION + 1;
    answer[0] = VERSION + 1;
    assert!(matches!(
        sponsor_answer(&hello, CODE),
        Err(PakeError::Format)
    ));
    assert!(matches!(
        host_finish(second, &answer),
        Err(PakeError::Format)
    ));
}

#[test]
fn a_seal_is_bound_to_its_pairing_and_direction() {
    let (host, sponsor) = confirmed_exchange();
    let sealed = host.seal(Seal::Details, PAIRING, b"details").unwrap();
    assert_eq!(
        sponsor.open(Seal::Details, "pairing-b", &sealed),
        Err(PakeError::Seal)
    );
    assert_eq!(
        sponsor.open(Seal::Reply, PAIRING, &sealed),
        Err(PakeError::Seal)
    );
}

#[test]
fn opening_rejects_tampering_or_truncation_of_the_seal() {
    let (host, sponsor) = confirmed_exchange();
    let mut sealed = host.seal(Seal::Details, PAIRING, b"details").unwrap();
    for index in [0, NONCE_BYTES, sealed.len() - 1] {
        sealed[index] ^= 1;
        assert_eq!(
            sponsor.open(Seal::Details, PAIRING, &sealed),
            Err(PakeError::Seal)
        );
        sealed[index] ^= 1;
    }
    for end in [
        0,
        NONCE_BYTES - 1,
        NONCE_BYTES + AEAD_TAG_BYTES - 1,
        sealed.len() - 1,
    ] {
        assert_eq!(
            sponsor.open(Seal::Details, PAIRING, &sealed[..end]),
            Err(PakeError::Seal)
        );
    }
}

#[test]
fn two_seals_of_the_same_plaintext_have_independent_nonces() {
    let (host, sponsor) = confirmed_exchange();
    let first = host.seal(Seal::Details, PAIRING, b"details").unwrap();
    let second = host.seal(Seal::Details, PAIRING, b"details").unwrap();
    assert_ne!(&first[..NONCE_BYTES], &second[..NONCE_BYTES]);
    for sealed in [first, second] {
        assert_eq!(
            sponsor.open(Seal::Details, PAIRING, &sealed).unwrap(),
            b"details"
        );
    }
}
