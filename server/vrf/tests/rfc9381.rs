//! flare-vrf against RFC 9381 Appendix B.3 (ECVRF-EDWARDS25519-SHA512-TAI,
//! Examples 16 to 18), and the proofs and keys it must refuse: a changed
//! proof, an `s` at or above q, a key of small order and an encoding RFC
//! 8032 §5.1.3 does not accept.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use flare_vrf::{PROOF_LEN, PublicKey, SecretKey};

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

fn array<const N: usize>(text: &str) -> [u8; N] {
    unhex(text).try_into().unwrap()
}

/// SK, PK, alpha, pi and beta of Examples 16, 17 and 18. Example 17's H is
/// found at ctr = 1, so the loop is tested past its first try.
const EXAMPLES: [[&str; 5]; 3] = [
    [
        "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
        "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
        "",
        "8657106690b5526245a92b003bb079ccd1a92130477671f6fc01ad16f26f723f26f8a57ccaed74ee1b190bed1f479d9727d2d0f9b005a6e456a35d4fb0daab1268a1b0db10836d9826a528ca76567805",
        "90cf1df3b703cce59e2a35b925d411164068269d7b2d29f3301c03dd757876ff66b71dda49d2de59d03450451af026798e8f81cd2e333de5cdf4f3e140fdd8ae",
    ],
    [
        "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb",
        "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
        "72",
        "f3141cd382dc42909d19ec5110469e4feae18300e94f304590abdced48aed5933bf0864a62558b3ed7f2fea45c92a465301b3bbf5e3e54ddf2d935be3b67926da3ef39226bbc355bdc9850112c8f4b02",
        "eb4440665d3891d668e7e0fcaf587f1b4bd7fbfe99d0eb2211ccec90496310eb5e33821bc613efb94db5e5b54c70a848a0bef4553a41befc57663b56373a5031",
    ],
    [
        "c5aa8df43f9f837bedb7442f31dcb7b166d38535076f094b85ce3a2e0b4458f7",
        "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025",
        "af82",
        "9bc0f79119cc5604bf02d23b4caede71393cedfbb191434dd016d30177ccbf8096bb474e53895c362d8628ee9f9ea3c0e52c7a5c691b6c18c9979866568add7a2d41b00b05081ed0f58ee5e31b3a970e",
        "645427e5d00c62a23fb703732fa5d892940935942101e456ecca7bb217c61c452118fec1219202a0edcf038bb6373241578be7217ba85a2687f7a0310b2df19f",
    ],
];

/// Example 16's key, alpha and proof.
fn example_16() -> (PublicKey, Vec<u8>, [u8; PROOF_LEN]) {
    let [_, pk, alpha, pi, _] = EXAMPLES[0];
    let key = PublicKey::from_bytes(&array(pk)).unwrap();
    (key, unhex(alpha), array(pi))
}

#[test]
fn rfc9381_b3_vectors() {
    for [sk, pk, alpha, pi, beta] in EXAMPLES {
        let secret = SecretKey::from_seed(&array(sk));
        assert_eq!(secret.public().to_bytes(), array::<32>(pk), "{pk}");
        let (proof, output) = secret.prove(&unhex(alpha)).unwrap();
        assert_eq!(proof, array::<80>(pi), "{pk}");
        assert_eq!(output, array::<64>(beta), "{pk}");
        let public = PublicKey::from_bytes(&array(pk)).unwrap();
        assert_eq!(public.verify(&unhex(alpha), &proof), Some(output), "{pk}");
    }
}

#[test]
fn a_proof_for_another_input_is_refused() {
    let (key, alpha, proof) = example_16();
    assert!(key.verify(&alpha, &proof).is_some());
    assert_eq!(key.verify(b"\x72", &proof), None);
    let other = PublicKey::from_bytes(&array(EXAMPLES[1][1])).unwrap();
    assert_eq!(other.verify(&alpha, &proof), None);
}

#[test]
fn a_changed_byte_of_c_or_s_is_refused() {
    let (key, alpha, proof) = example_16();
    for at in [32, 47, 48, 70] {
        let mut changed = proof;
        changed[at] ^= 1;
        assert_eq!(key.verify(&alpha, &changed), None, "byte {at}");
    }
}

#[test]
fn an_s_at_or_above_q_is_refused() {
    let (key, alpha, proof) = example_16();
    // s + q is Example 16's `s` written again: a verifier that reduces `s`
    // instead of refusing it would accept this proof.
    let s_plus_q = "14a6c656cb68b83c2d4055f28ed48a2768a1b0db10836d9826a528ca76567815";
    let q = "edd3f55c1a631258d69cf7a2def9de1400000000000000000000000000000010";
    for s in [s_plus_q, q] {
        let mut changed = proof;
        changed[48..].copy_from_slice(&unhex(s));
        assert_eq!(key.verify(&alpha, &changed), None, "{s}");
    }
}

#[test]
fn a_small_order_key_is_refused() {
    let identity = array("0100000000000000000000000000000000000000000000000000000000000000");
    let eight = array("c7176a703d4dd84fba3c0b760d10670f2a2053fa2c39ccc64ec7fd7792ac037a");
    assert_eq!(PublicKey::from_bytes(&identity), None);
    assert_eq!(PublicKey::from_bytes(&eight), None);
}

/// The decoder Gamma and `encode_to_curve` use: the test that fails if the
/// encoding is not compared again.
#[test]
fn a_point_that_is_not_canonical_is_refused() {
    let three = array("0300000000000000000000000000000000000000000000000000000000000000");
    let above_p = array("f0ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f");
    assert!(PublicKey::from_bytes(&three).is_some());
    assert_eq!(PublicKey::from_bytes(&above_p), None);
}

/// A second case, not the test of the decoder: the challenge refuses this
/// Gamma as well.
#[test]
fn a_gamma_that_is_not_canonical_is_refused() {
    let (key, alpha, proof) = example_16();
    let mut changed = proof;
    changed[..32].copy_from_slice(&unhex(
        "edffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
    ));
    assert_eq!(key.verify(&alpha, &changed), None);
}
