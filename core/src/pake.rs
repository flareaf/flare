//! CPace draft-21 over Ristretto255/SHA-512 for agent pairing: both key
//! confirmations, check words and sealed details and reply (docs/guidelines/agents.md
//! A5; docs/guidelines/envelopes.md E3; tmp/flare-backend/audit/m6-security.md C2).

#[doc(hidden)]
pub mod draft;
#[cfg(test)]
mod tests;

use chacha20poly1305::{AeadInPlace, ChaCha20Poly1305, KeyInit};
use curve25519_dalek::scalar::Scalar;
use hkdf::{Hkdf, HkdfExtract};
use sha2::{Digest, Sha256, Sha512};
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

use crate::{codec::random, words::WORDS};

pub const DSI: &[u8] = b"CPaceRistretto255";
const CI: &[u8] = b"\x10flare pairing v1"; // lv_cat(b"flare pairing v1")
const AD_HOST: &[u8] = b"flare host";
const AD_SPONSOR: &[u8] = b"flare sponsor";
const VERSION: u8 = 1;
const SID_BYTES: usize = 16;
const SHARE_BYTES: usize = 32;
const CONFIRM_BYTES: usize = 64;
const NONCE_BYTES: usize = 12;
const AEAD_TAG_BYTES: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PakeError {
    Format,
    Password,
    Identity,
    Confirm,
    Seal,
}

/// The host's pending exchange. Only the zeroized scalar is kept, not the code.
pub struct HostStart {
    scalar: Zeroizing<Scalar>,
    sid: [u8; SID_BYTES],
    ya: [u8; SHARE_BYTES],
}

/// One exchange. The intermediate session key is zeroized on drop.
pub struct PakeSession {
    isk: Zeroizing<[u8; 64]>,
    sid: [u8; SID_BYTES],
    ya: [u8; SHARE_BYTES],
    words: [&'static str; 3],
}

#[derive(Clone, Copy)]
pub enum Seal {
    Details,
    Reply,
}

/// Start before a pairing id exists. `hello` is version, random sid, public share.
pub fn host_start(password: &str) -> Result<(HostStart, Vec<u8>), PakeError> {
    let prs = password_bytes(password)?;
    let sid = random();
    let scalar = sample_scalar();
    let generator = draft::generator(prs, CI, &sid);
    let ya = draft::public_share(&scalar, &generator);
    let mut hello = Vec::with_capacity(1 + SID_BYTES + SHARE_BYTES);
    hello.push(VERSION);
    hello.extend_from_slice(&sid);
    hello.extend_from_slice(&ya);
    Ok((HostStart { scalar, sid, ya }, hello))
}

/// Respond with version, public share and sponsor confirmation tag. The sponsor
/// must call `check_host` successfully before opening or interpreting details.
pub fn sponsor_answer(hello: &[u8], password: &str) -> Result<(PakeSession, Vec<u8>), PakeError> {
    let prs = password_bytes(password)?;
    let (sid, ya) = flight::<SID_BYTES>(hello)?;
    let ya = ya.try_into().map_err(|_| PakeError::Format)?;
    let scalar = sample_scalar();
    let shared = draft::shared_secret(&scalar, ya).ok_or(PakeError::Identity)?;
    let generator = draft::generator(prs, CI, sid);
    let yb = draft::public_share(&scalar, &generator);
    let session = PakeSession::from_shared(*sid, *ya, yb, shared.as_bytes())?;
    let mut answer = Vec::with_capacity(1 + SHARE_BYTES + CONFIRM_BYTES);
    answer.push(VERSION);
    answer.extend_from_slice(&yb);
    answer.extend_from_slice(&session.tag(&yb, AD_SPONSOR));
    Ok((session, answer))
}

/// Consume the host's pending exchange. No session to seal details with is
/// returned unless the sponsor's key confirmation succeeds.
pub fn host_finish(start: HostStart, answer: &[u8]) -> Result<PakeSession, PakeError> {
    let (yb, tag) = flight::<SHARE_BYTES>(answer)?;
    let tag: &[u8; CONFIRM_BYTES] = tag.try_into().map_err(|_| PakeError::Format)?;
    let shared = draft::shared_secret(&start.scalar, yb).ok_or(PakeError::Identity)?;
    let session = PakeSession::from_shared(start.sid, start.ya, *yb, shared.as_bytes())?;
    check_tag(&session.tag(yb, AD_SPONSOR), tag)?;
    Ok(session)
}

impl PakeSession {
    fn from_shared(
        sid: [u8; SID_BYTES],
        ya: [u8; SHARE_BYTES],
        yb: [u8; SHARE_BYTES],
        shared: &[u8; SHARE_BYTES],
    ) -> Result<Self, PakeError> {
        let isk = Zeroizing::new(draft::isk(&sid, shared, &ya, AD_HOST, &yb, AD_SPONSOR));
        let mut bytes = Zeroizing::new([0; 8]);
        Hkdf::<Sha256>::new(Some(&sid), isk.as_slice())
            .expand(b"flare check words v1", bytes.as_mut())
            .map_err(|_| PakeError::Seal)?;
        let bits = Zeroizing::new(u64::from_be_bytes(*bytes));
        // An 11-bit index always fits the checked 2048-word embedded list.
        let words = [53, 42, 31].map(|shift| WORDS[((*bits >> shift) & 0x7ff) as usize]);
        Ok(Self {
            isk,
            sid,
            ya,
            words,
        })
    }

    /// The host's confirmation tag, sent with details.
    pub fn host_tag(&self) -> [u8; 64] {
        self.tag(&self.ya, AD_HOST)
    }

    /// The sponsor must abort on failure, before opening or interpreting details.
    pub fn check_host(&self, tag: &[u8]) -> Result<(), PakeError> {
        check_tag(&self.host_tag(), tag)
    }

    pub fn check_words(&self) -> [&'static str; 3] {
        self.words
    }

    /// Seal as `nonce || ciphertext || tag`. The nonce is fresh on every call,
    /// and the outer version and host confirmation, if any, are added by the caller.
    pub fn seal(
        &self,
        which: Seal,
        pairing_id: &str,
        plaintext: &[u8],
    ) -> Result<Vec<u8>, PakeError> {
        let cipher = self.cipher(which)?;
        let nonce = random::<NONCE_BYTES>();
        let mut sealed = Vec::with_capacity(NONCE_BYTES + plaintext.len() + AEAD_TAG_BYTES);
        sealed.extend_from_slice(&nonce);
        sealed.extend_from_slice(plaintext);
        let tag = cipher.encrypt_in_place_detached(
            (&nonce).into(),
            pairing_id.as_bytes(),
            &mut sealed[NONCE_BYTES..],
        );
        match tag {
            Ok(tag) => {
                sealed.extend_from_slice(&tag);
                Ok(sealed)
            }
            Err(_) => {
                sealed.zeroize();
                Err(PakeError::Seal)
            }
        }
    }

    /// Open a seal for this pairing and direction. For `Details`, the sponsor
    /// must first verify the outer host confirmation tag with `check_host`.
    pub fn open(&self, which: Seal, pairing_id: &str, sealed: &[u8]) -> Result<Vec<u8>, PakeError> {
        let (nonce, payload) = sealed
            .split_first_chunk::<NONCE_BYTES>()
            .ok_or(PakeError::Seal)?;
        let (ciphertext, tag) = payload
            .split_last_chunk::<AEAD_TAG_BYTES>()
            .ok_or(PakeError::Seal)?;
        let cipher = self.cipher(which)?;
        let mut plaintext = ciphertext.to_vec();
        cipher
            .decrypt_in_place_detached(
                nonce.into(),
                pairing_id.as_bytes(),
                &mut plaintext,
                tag.into(),
            )
            .map_err(|_| PakeError::Seal)?;
        Ok(plaintext)
    }

    fn tag(&self, share: &[u8; SHARE_BYTES], ad: &[u8]) -> [u8; CONFIRM_BYTES] {
        let mut hash = Sha512::new();
        hash.update(b"CPaceMac");
        hash.update(self.sid);
        hash.update(self.isk.as_slice());
        let mut mac_key = Zeroizing::new([0; 64]);
        hash.finalize_into((&mut *mac_key).into());
        // HKDF-Extract is HMAC with the salt as key (RFC 5869 Section 2.2).
        let mut mac = HkdfExtract::<Sha512>::new(Some(mac_key.as_slice()));
        draft::write_framed(&[share, ad], |bytes| mac.input_ikm(bytes));
        mac.finalize().0.into()
    }

    fn cipher(&self, which: Seal) -> Result<ChaCha20Poly1305, PakeError> {
        let info: &[u8] = match which {
            Seal::Details => b"flare pairing details v1",
            Seal::Reply => b"flare pairing reply v1",
        };
        let mut key = Zeroizing::new([0; 32]);
        Hkdf::<Sha256>::new(Some(&self.sid), self.isk.as_slice())
            .expand(info, key.as_mut())
            .map_err(|_| PakeError::Seal)?;
        Ok(ChaCha20Poly1305::new((&*key).into()))
    }
}

fn password_bytes(password: &str) -> Result<&[u8], PakeError> {
    let bytes = password.as_bytes();
    if bytes.len() != 4 || !bytes.iter().all(u8::is_ascii_digit) {
        return Err(PakeError::Password);
    }
    Ok(bytes)
}

fn sample_scalar() -> Zeroizing<Scalar> {
    // Exact uniform sampling in the scalar field, excluding the identity.
    // Its order has 253 bits; rejection succeeds in about half the draws.
    loop {
        let mut candidate = Zeroizing::new(random::<32>());
        candidate[31] &= 0x1f;
        if let Some(scalar) = Option::<Scalar>::from(Scalar::from_canonical_bytes(*candidate)) {
            let scalar = Zeroizing::new(scalar);
            if !bool::from(scalar.ct_eq(&Scalar::ZERO)) {
                return scalar;
            }
        }
    }
}

fn flight<const N: usize>(wire: &[u8]) -> Result<(&[u8; N], &[u8]), PakeError> {
    let Some((&VERSION, payload)) = wire.split_first() else {
        return Err(PakeError::Format);
    };
    payload.split_first_chunk().ok_or(PakeError::Format)
}

fn check_tag(expected: &[u8; CONFIRM_BYTES], actual: &[u8]) -> Result<(), PakeError> {
    if bool::from(expected.as_slice().ct_eq(actual)) {
        Ok(())
    } else {
        Err(PakeError::Confirm)
    }
}
