//! ECVRF-EDWARDS25519-SHA512-TAI (RFC 9381 §5, §5.5), on curve25519-dalek: the directory proves a name's slot with it and every client verifies the proof (docs/guidelines/keys.md K5, K6). Pinned by RFC 9381 Appendix B.3 and contracts/vrf.json; nothing here panics.
//!
//! The suite: `suite_string` 0x03, edwards25519 with cofactor 8, SHA-512,
//! a proof of 80 bytes (Gamma 32, c 16, s 32) and an output of 64,
//! try-and-increment hashing to the curve salted with the public key,
//! nonces as RFC 8032 makes them, and `validate_key` on. An output is had
//! only from `prove` or from `verify` (§5.2): `proof_to_hash` is private.
//!
//! Every copy of the secret this crate makes is wiped when it is done
//! with: the key on drop, the clamped scalar bytes, the nonce and the
//! nonce hash. sha2 0.10 does not clear its own block buffer, so the
//! hash states that absorbed the seed and the nonce are not wiped.

use curve25519_dalek::edwards::{CompressedEdwardsY, EdwardsPoint};
use curve25519_dalek::scalar::{Scalar, clamp_integer};
use curve25519_dalek::traits::IsIdentity;
use sha2::{Digest, Sha512};
use zeroize::Zeroize;

/// Bytes in a proof: Gamma, c and s.
pub const PROOF_LEN: usize = 80;
/// Bytes in an output (beta).
pub const OUTPUT_LEN: usize = 64;

const SUITE: u8 = 0x03;
/// Bytes in a point's encoding, and in a scalar's.
const POINT_LEN: usize = 32;
/// Bytes in a challenge.
const C_LEN: usize = 16;

/// The secret scalar, the nonce half of SHA-512(seed) and the public key.
/// No Debug; zeroized on drop.
pub struct SecretKey {
    scalar: Scalar,
    nonce: [u8; 32],
    public: PublicKey,
}

/// A public key that decodes canonically and is not of small order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublicKey {
    point: EdwardsPoint,
    bytes: [u8; 32],
}

impl SecretKey {
    /// RFC 8032 §5.1.5: the scalar is the clamped lower half of
    /// SHA-512(seed), the nonce key its upper half.
    pub fn from_seed(seed: &[u8; 32]) -> SecretKey {
        let mut hashed = Sha512::digest(seed);
        let (mut lower, mut nonce) = ([0u8; 32], [0u8; 32]);
        lower.copy_from_slice(&hashed[..32]);
        nonce.copy_from_slice(&hashed[32..]);
        let mut clamped = clamp_integer(lower);
        let scalar = Scalar::from_bytes_mod_order(clamped);
        clamped.zeroize();
        hashed.as_mut_slice().zeroize();
        lower.zeroize();
        let point = EdwardsPoint::mul_base(&scalar);
        let public = PublicKey {
            point,
            bytes: point.compress().to_bytes(),
        };
        let key = SecretKey {
            scalar,
            nonce,
            public,
        };
        // `nonce` is `Copy`: the local outlives the move.
        nonce.zeroize();
        key
    }

    pub fn public(&self) -> PublicKey {
        self.public
    }

    /// The proof and the output for `alpha` (§5.1). `None` only if no
    /// counter below 256 hashes to a point, which no input is known to do.
    pub fn prove(&self, alpha: &[u8]) -> Option<([u8; PROOF_LEN], [u8; OUTPUT_LEN])> {
        let h = encode_to_curve(&self.public.bytes, alpha)?;
        let gamma = self.scalar * h;
        let mut wide = [0u8; 64];
        let mut k_string = Sha512::new()
            .chain_update(self.nonce)
            .chain_update(h.compress().as_bytes())
            .finalize();
        wide.copy_from_slice(&k_string);
        k_string.as_mut_slice().zeroize();
        let mut k = Scalar::from_bytes_mod_order_wide(&wide);
        wide.zeroize();
        let c = challenge(&[
            self.public.point,
            h,
            gamma,
            EdwardsPoint::mul_base(&k),
            k * h,
        ]);
        let s = k + scalar_of(&c) * self.scalar;
        k.zeroize();
        let mut proof = [0u8; PROOF_LEN];
        proof[..POINT_LEN].copy_from_slice(gamma.compress().as_bytes());
        proof[POINT_LEN..POINT_LEN + C_LEN].copy_from_slice(&c);
        proof[POINT_LEN + C_LEN..].copy_from_slice(s.as_bytes());
        Some((proof, proof_to_hash(&gamma)))
    }
}

impl Drop for SecretKey {
    fn drop(&mut self) {
        self.scalar.zeroize();
        self.nonce.zeroize();
    }
}

impl PublicKey {
    /// `string_to_point`, then `validate_key`: `None` for an encoding RFC
    /// 8032 refuses or a point of small order.
    pub fn from_bytes(bytes: &[u8; 32]) -> Option<PublicKey> {
        let point = string_to_point(bytes)?;
        (!point.is_small_order()).then_some(PublicKey {
            point,
            bytes: *bytes,
        })
    }

    pub fn to_bytes(&self) -> [u8; 32] {
        self.bytes
    }

    /// The output `proof` proves for `alpha` under this key (§5.3), or
    /// `None`. Everything compared is public, so `==` is enough.
    pub fn verify(&self, alpha: &[u8], proof: &[u8; PROOF_LEN]) -> Option<[u8; OUTPUT_LEN]> {
        let (gamma, rest) = proof.split_at(POINT_LEN);
        let (c, s) = rest.split_at(C_LEN);
        let gamma = string_to_point(&gamma.try_into().ok()?)?;
        let c: [u8; C_LEN] = c.try_into().ok()?;
        let s: [u8; 32] = s.try_into().ok()?;
        let s: Scalar = Option::from(Scalar::from_canonical_bytes(s))?;
        let h = encode_to_curve(&self.bytes, alpha)?;
        let c_scalar = scalar_of(&c);
        let u = EdwardsPoint::vartime_double_scalar_mul_basepoint(&(-c_scalar), &self.point, &s);
        let v = s * h - c_scalar * gamma;
        let again = challenge(&[self.point, h, gamma, u, v]);
        (again == c).then(|| proof_to_hash(&gamma))
    }
}

/// RFC 8032 §5.1.3: `decompress` also takes a `y` at or above p and an
/// `x` of 0 with its sign bit set, which the RFC refuses; encoding the
/// point again refuses both.
fn string_to_point(bytes: &[u8; 32]) -> Option<EdwardsPoint> {
    let point = CompressedEdwardsY(*bytes).decompress()?;
    (point.compress().as_bytes() == bytes).then_some(point)
}

/// §5.4.1.1: SHA-512 of the suite, 0x01, the public key, `alpha`, the
/// counter and 0x00, for each counter from 0, until the first 32 bytes
/// decode to a point that is not of small order; that point times the
/// cofactor.
fn encode_to_curve(public: &[u8; 32], alpha: &[u8]) -> Option<EdwardsPoint> {
    (0..=u8::MAX).find_map(|ctr| {
        let hash = Sha512::new()
            .chain_update([SUITE, 0x01])
            .chain_update(public)
            .chain_update(alpha)
            .chain_update([ctr, 0x00])
            .finalize();
        let candidate: [u8; 32] = hash.get(..32)?.try_into().ok()?;
        let point = string_to_point(&candidate)?.mul_by_cofactor();
        (!point.is_identity()).then_some(point)
    })
}

/// §5.4.3: the first 16 bytes of SHA-512 of the suite, 0x02, the five
/// points and 0x00.
fn challenge(points: &[EdwardsPoint; 5]) -> [u8; C_LEN] {
    let mut hasher = Sha512::new().chain_update([SUITE, 0x02]);
    for point in points {
        hasher.update(point.compress().as_bytes());
    }
    hasher.update([0x00]);
    let mut c = [0u8; C_LEN];
    c.copy_from_slice(&hasher.finalize()[..C_LEN]);
    c
}

/// A challenge read little-endian as a scalar: below 2^128, so never
/// reduced.
fn scalar_of(c: &[u8; C_LEN]) -> Scalar {
    let mut bytes = [0u8; 32];
    bytes[..C_LEN].copy_from_slice(c);
    Scalar::from_bytes_mod_order(bytes)
}

/// §5.2: SHA-512 of the suite, 0x03, the cofactor times Gamma and 0x00.
fn proof_to_hash(gamma: &EdwardsPoint) -> [u8; OUTPUT_LEN] {
    let beta = Sha512::new()
        .chain_update([SUITE, 0x03])
        .chain_update(gamma.mul_by_cofactor().compress().as_bytes())
        .chain_update([0x00])
        .finalize();
    let mut output = [0u8; OUTPUT_LEN];
    output.copy_from_slice(&beta);
    output
}
