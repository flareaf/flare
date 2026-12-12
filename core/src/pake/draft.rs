//! CPace draft-21 Ristretto255/SHA-512 primitives and vector hooks
//! (docs/guidelines/agents.md A5; docs/guidelines/envelopes.md E3).
//!
//! Raw encodings are exposed here for published vectors, not for pairing callers.

use curve25519_dalek::{
    ristretto::{CompressedRistretto, RistrettoPoint},
    scalar::Scalar,
    traits::IsIdentity,
};
use sha2::{Digest, Sha512};
use zeroize::Zeroizing;

use super::DSI;

const SHA512_BLOCK: usize = 128;
const DSI_ISK: &[u8] = b"CPaceRistretto255_ISK";

/// Unsigned LEB128 length followed by the data (Appendix A.1.1).
pub fn prepend_len(data: &[u8]) -> Vec<u8> {
    lv_cat(&[data])
}

/// Concatenate individually length-prefixed fields (Appendix A.1.3).
pub fn lv_cat(parts: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::with_capacity(parts.iter().map(|part| framed_len(part.len())).sum());
    write_framed(parts, |bytes| out.extend_from_slice(bytes));
    out
}

/// Construct the padded hash input (Section 8.1 and Appendix A.2).
/// The returned bytes contain `prs` and are secret for live exchanges.
pub fn generator_string(
    dsi: &[u8],
    prs: &[u8],
    ci: &[u8],
    sid: &[u8],
    s_in_bytes: usize,
) -> Vec<u8> {
    let head = framed_len(dsi.len()) + framed_len(prs.len());
    let padding = s_in_bytes.saturating_sub(1 + head);
    let capacity = head + framed_len(padding) + framed_len(ci.len()) + framed_len(sid.len());
    let mut out = Vec::with_capacity(capacity);
    write_framed(&[dsi, prs], |bytes| out.extend_from_slice(bytes));
    write_length(padding, |byte| out.push(byte));
    out.resize(out.len() + padding, 0);
    write_framed(&[ci, sid], |bytes| out.extend_from_slice(bytes));
    out
}

/// Encode the password-derived Ristretto255 generator for the draft vectors.
pub fn calculate_generator(prs: &[u8], ci: &[u8], sid: &[u8]) -> [u8; 32] {
    generator(prs, ci, sid).compress().to_bytes()
}

/// Multiply an encoded point by a little-endian scalar reduced modulo the group order.
pub fn scalar_mult(scalar_le: &[u8; 32], point: &[u8; 32]) -> Option<[u8; 32]> {
    let point = CompressedRistretto(*point).decompress()?;
    let scalar = Zeroizing::new(Scalar::from_bytes_mod_order(*scalar_le));
    Some(public_share(&scalar, &point))
}

/// Like `scalar_mult`, but fail on invalid inputs or an identity product (Section 7.2).
pub fn scalar_mult_vfy(scalar_le: &[u8; 32], point: &[u8; 32]) -> Option<[u8; 32]> {
    let scalar = Zeroizing::new(Scalar::from_bytes_mod_order(*scalar_le));
    shared_secret(&scalar, point).map(|secret| secret.to_bytes())
}

/// The transcript with A before B (Appendix A.3.4).
pub fn transcript_ir(ya: &[u8], ada: &[u8], yb: &[u8], adb: &[u8]) -> Vec<u8> {
    lv_cat(&[ya, ada, yb, adb])
}

/// The intermediate session key (Section 7.2). Not a wire value.
pub fn isk(sid: &[u8], k: &[u8; 32], ya: &[u8], ada: &[u8], yb: &[u8], adb: &[u8]) -> [u8; 64] {
    let mut hash = Sha512::new();
    write_framed(&[DSI_ISK, sid, k, ya, ada, yb, adb], |bytes| {
        hash.update(bytes)
    });
    let mut out = [0; 64];
    hash.finalize_into((&mut out).into());
    out
}

pub(super) fn generator(prs: &[u8], ci: &[u8], sid: &[u8]) -> Zeroizing<RistrettoPoint> {
    let input = Zeroizing::new(generator_string(DSI, prs, ci, sid, SHA512_BLOCK));
    let mut hash = Sha512::new();
    hash.update(input.as_slice());
    let mut uniform = Zeroizing::new([0; 64]);
    hash.finalize_into((&mut *uniform).into());
    Zeroizing::new(RistrettoPoint::from_uniform_bytes(&uniform))
}

pub(super) fn public_share(scalar: &Scalar, generator: &RistrettoPoint) -> [u8; 32] {
    Zeroizing::new(generator * scalar).compress().to_bytes()
}

pub(super) fn shared_secret(
    scalar: &Scalar,
    peer: &[u8; 32],
) -> Option<Zeroizing<CompressedRistretto>> {
    let point = CompressedRistretto(*peer).decompress()?;
    let secret = Zeroizing::new(point * scalar);
    if secret.is_identity() {
        return None;
    }
    Some(Zeroizing::new(secret.compress()))
}

fn framed_len(len: usize) -> usize {
    let bits = (usize::BITS - len.leading_zeros()).max(1);
    len + bits.div_ceil(7) as usize
}

pub(super) fn write_framed(parts: &[&[u8]], mut write: impl FnMut(&[u8])) {
    for part in parts {
        write_length(part.len(), |byte| write(&[byte]));
        write(part);
    }
}

fn write_length(mut len: usize, mut write: impl FnMut(u8)) {
    loop {
        let low = (len & 0x7f) as u8;
        len >>= 7;
        if len == 0 {
            write(low);
            return;
        }
        write(low | 0x80);
    }
}
