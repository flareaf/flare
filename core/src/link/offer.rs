//! The identity seed goes only to the joining device in an offer bound to the exact window (docs/guidelines/envelopes.md E3, E5;
//! docs/guidelines/keys.md K8; ARCHITECTURE.md D5, D12).

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ed25519_dalek::SigningKey;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::codec::b64url;
use crate::seal::{OVERHEAD, open_with, seal_to};
use crate::text::clean_name;

use super::code::WindowId;

// V2 offers carry a recovery key: the shipped 1.0.x app still seals them,
// so a new device opens them and drops the key. V3 carries none.
const V2: &[u8] = b"flare link offer v2\0";
const V3: &[u8] = b"flare link offer v3\0";
pub(super) const MAX_SEALED: usize = 4096;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Offer {
    pub identity_seed: Seed,
    /// Present only in a V2 offer; read so the offer parses, then dropped.
    #[serde(
        default,
        deserialize_with = "present_seed",
        skip_serializing_if = "Option::is_none"
    )]
    pub recovery_key: Option<Seed>,
    pub server: String,
    pub cell_host: String,
    pub own_group_id: String,
    pub account_name: String,
    pub approver: String,
    pub approver_device_id: String,
}

fn present_seed<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Seed>, D::Error> {
    // A missing field is valid for V3; an explicit null is never valid.
    Seed::deserialize(deserializer).map(Some)
}

pub(crate) struct Seed(Zeroizing<[u8; 32]>);

impl Seed {
    pub(crate) fn new(seed: &[u8; 32]) -> Self {
        let mut owned = Zeroizing::new([0; 32]);
        owned.copy_from_slice(seed);
        Self(owned)
    }

    pub(crate) fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl Serialize for Seed {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut buf = Zeroizing::new([0; 43]);
        let size = URL_SAFE_NO_PAD
            .encode_slice(self.as_bytes(), &mut buf[..])
            .map_err(serde::ser::Error::custom)?;
        let text = std::str::from_utf8(&buf[..size]).map_err(serde::ser::Error::custom)?;
        serializer.serialize_str(text)
    }
}

impl<'de> Deserialize<'de> for Seed {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = <&str>::deserialize(deserializer)?;
        let mut seed = Zeroizing::new([0; 32]);
        if text.len() != 43
            || URL_SAFE_NO_PAD
                .decode_slice(text, &mut seed[..])
                .map_err(serde::de::Error::custom)?
                != seed.len()
        {
            return Err(serde::de::Error::custom("invalid offer seed"));
        }
        Ok(Self(seed))
    }
}

pub(crate) fn seal(offer: &Offer, device_key: &[u8; 32], window: &WindowId) -> Option<Vec<u8>> {
    if offer.recovery_key.is_some() {
        return None;
    }
    seal_in(offer, device_key, window, V3)
}

fn seal_in(
    offer: &Offer,
    device_key: &[u8; 32],
    window: &WindowId,
    version: &[u8],
) -> Option<Vec<u8>> {
    // A fixed buffer cannot leave an unwiped old allocation when JSON grows.
    let mut plain = Zeroizing::new([0; MAX_SEALED - OVERHEAD]);
    let mut tail = &mut plain[..];
    serde_json::to_writer(&mut tail, offer).ok()?;
    let len = MAX_SEALED - OVERHEAD - tail.len();
    let info = context(version, window, device_key);
    seal_to(device_key, &info, &plain[..len])
}

pub(crate) fn open(sealed: &[u8], device: &SigningKey, window: &WindowId) -> Option<Offer> {
    if sealed.len() > MAX_SEALED {
        return None;
    }
    let recipient = device.verifying_key();
    let recipient = recipient.as_bytes();
    let (plain, legacy) = match open_with(device, &context(V3, window, recipient), sealed) {
        Some(plain) => (plain, false),
        None => (
            open_with(device, &context(V2, window, recipient), sealed)?,
            true,
        ),
    };
    let mut offer: Offer = serde_json::from_slice(&plain).ok()?;
    // Seed zeroizes when the V2 recovery key is dropped here.
    if offer.recovery_key.take().is_some() != legacy {
        return None;
    }
    offer.account_name = clean_name(&offer.account_name)?;
    offer.approver = clean_name(&offer.approver)?;
    Some(offer)
}

fn context(version: &[u8], window: &WindowId, device_key: &[u8; 32]) -> Vec<u8> {
    let mut info = Vec::with_capacity(version.len() + window.as_str().len() + 1 + device_key.len());
    info.extend_from_slice(version);
    info.extend_from_slice(window.as_str().as_bytes());
    info.push(0);
    info.extend_from_slice(device_key);
    info
}

/// Both devices compute this from the identity, exact recipient and window.
/// A same-server account with copied display names derives a different code.
pub(super) fn comparison(identity: &[u8; 32], device_key: &[u8; 32], window: &WindowId) -> String {
    let mut digest = Sha256::new();
    digest.update(b"flare link comparison v1\0");
    digest.update(window.as_str().as_bytes());
    digest.update([0]);
    digest.update(device_key);
    digest.update(identity);
    b64url(&digest.finalize()[..12])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offer_names_are_cleaned_and_the_seed_is_bound_to_the_window() -> Result<(), &'static str> {
        let device = SigningKey::from_bytes(&[7; 32]);
        let public = device.verifying_key().to_bytes();
        let window =
            WindowId::parse("aaaaaaaaaaaaaaaaaaaaaaaaae@localhost:4181").ok_or("invalid window")?;
        let other =
            WindowId::parse("aaaaaaaaaaaaaaaaaaaaaaaaae@localhost:4182").ok_or("invalid window")?;
        let mut offer = Offer {
            identity_seed: Seed::new(&[42; 32]),
            recovery_key: None,
            server: "flare.test".to_owned(),
            cell_host: "a.flare.test".to_owned(),
            own_group_id: "aaaaaaaaaaaaaaaaaaaaaaaaai@a.flare.test".to_owned(),
            account_name: "  Ana  ".to_owned(),
            approver: "  Phone  ".to_owned(),
            approver_device_id: "aaaaaaaaaaaaaaaaaaaaaaaaae@a.flare.test".to_owned(),
        };
        let sealed = seal(&offer, &public, &window).ok_or("could not seal")?;
        assert!(open_with(&device, &context(V2, &window, &public), &sealed).is_none());
        assert!(open(&sealed, &device, &other).is_none());
        let mut other_sign = public;
        other_sign[31] ^= 0x80;
        let to_other = seal(&offer, &other_sign, &window).ok_or("could not seal to other sign")?;
        assert!(open(&to_other, &device, &window).is_none());
        let received = open(&sealed, &device, &window).ok_or("could not open")?;
        assert_eq!(received.identity_seed.as_bytes(), &[42; 32]);
        assert!(received.recovery_key.is_none());
        assert_eq!(received.account_name, "Ana");
        assert_eq!(received.approver, "Phone");
        assert_eq!(received.approver_device_id, offer.approver_device_id);
        assert_eq!(received.own_group_id, offer.own_group_id);
        let v1 = seal_in(&offer, &public, &window, b"flare link offer v1\0")
            .ok_or("cannot build fixture")?;
        assert!(open(&v1, &device, &window).is_none());
        let v2_missing_key = seal_in(&offer, &public, &window, V2).ok_or("cannot build fixture")?;
        assert!(open(&v2_missing_key, &device, &window).is_none());

        offer.recovery_key = Some(Seed::new(&[24; 32]));
        assert!(seal(&offer, &public, &window).is_none());
        let v2 = seal_in(&offer, &public, &window, V2).ok_or("cannot build fixture")?;
        let shipped = open(&v2, &device, &window).ok_or("cannot open a V2 offer")?;
        assert_eq!(shipped.identity_seed.as_bytes(), &[42; 32]);
        assert!(shipped.recovery_key.is_none());
        assert_eq!(shipped.account_name, "Ana");
        let v3_with_key = seal_in(&offer, &public, &window, V3).ok_or("cannot build fixture")?;
        assert!(open(&v3_with_key, &device, &window).is_none());

        offer.recovery_key = None;
        offer.server = "a".repeat(MAX_SEALED);
        assert!(seal(&offer, &public, &window).is_none());
        Ok(())
    }
}
