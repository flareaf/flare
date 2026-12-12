//! Hashing, encoding and comparing secrets (docs/guidelines/keys.md K3, K4;
//! docs/guidelines/agents.md A2): a secret is kept as its SHA-256 and
//! compared in constant time. Every value in a JSON body is base64url
//! without padding. An agent's token is minted here and shown once.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::RngCore;
use rand::rngs::OsRng;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// Base64url without padding.
pub fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// The bytes of base64url text without padding. Padding, or any other
/// alphabet, is refused.
pub fn unb64(text: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(text).ok()
}

/// Whether two secrets are equal, in a time that depends only on their
/// lengths (K4).
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.ct_eq(b).into()
}

/// `N` bytes from the operating system's random source.
pub fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    OsRng.fill_bytes(&mut bytes);
    bytes
}

/// What an agent's token begins with.
const AGENT_PREFIX: &str = "flare_";
/// The length of an agent token's selector: lowercase letters and digits.
const SELECTOR_LEN: usize = 16;
/// The length of its secret: 32 bytes in base64url.
const SECRET_LEN: usize = 43;
const SELECTOR_ALPHABET: &[u8; 36] = b"abcdefghijklmnopqrstuvwxyz0123456789";

/// An agent token as it is minted: the text, shown once, and what the
/// server keeps of it.
pub struct MintedToken {
    pub text: String,
    pub selector: String,
    /// SHA-256 of the whole text: what `agents.token_hash` holds.
    pub hash: [u8; 32],
}

/// A new agent token, `flare_<16 of a-z0-9>_<32 random bytes, base64url>`.
pub fn mint_agent_token() -> MintedToken {
    let mut selector = String::with_capacity(SELECTOR_LEN);
    while selector.len() < SELECTOR_LEN {
        // Only bytes below 252 (seven times 36) are used, so every
        // character is as likely as every other.
        for byte in random::<32>() {
            if byte < 252 && selector.len() < SELECTOR_LEN {
                selector.push(char::from(SELECTOR_ALPHABET[usize::from(byte % 36)]));
            }
        }
    }
    let text = format!("{AGENT_PREFIX}{selector}_{}", b64(&random::<32>()));
    let hash = sha256(text.as_bytes());
    MintedToken {
        text,
        selector,
        hash,
    }
}

/// The selector and the secret of a text of exactly an agent token's shape,
/// and `None` for any other.
pub fn split_agent_token(text: &str) -> Option<(&str, &str)> {
    let rest = text.strip_prefix(AGENT_PREFIX)?;
    if rest.len() != SELECTOR_LEN + 1 + SECRET_LEN || !rest.is_ascii() {
        return None;
    }
    let (selector, secret) = rest.split_at(SELECTOR_LEN);
    let secret = secret.strip_prefix('_')?;
    let selector_ok = selector
        .bytes()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit());
    let secret_ok = unb64(secret).is_some_and(|bytes| bytes.len() == 32);
    (selector_ok && secret_ok).then_some((selector, secret))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn b64_round_trips_and_refuses_padding() {
        // 0xfb 0xff encodes to `-_8`: the two characters base64url changes.
        assert_eq!(b64(&[0xfb, 0xff]), "-_8");
        assert_eq!(unb64("-_8"), Some(vec![0xfb, 0xff]));
        assert_eq!(unb64("-_8="), None);
        assert_eq!(unb64("+/8"), None);
        let bytes = random::<32>();
        assert_eq!(unb64(&b64(&bytes)), Some(bytes.to_vec()));
    }

    #[test]
    fn ct_eq_needs_equal_length_and_bytes() {
        assert!(ct_eq(b"secret", b"secret"));
        assert!(!ct_eq(b"secret", b"secreT"));
        assert!(!ct_eq(b"secret", b"secre"));
        assert!(ct_eq(b"", b""));
    }

    #[test]
    fn agent_tokens_have_one_shape() {
        let minted = mint_agent_token();
        assert_eq!(minted.text.len(), 66);
        assert_eq!(minted.hash, sha256(minted.text.as_bytes()));
        let (selector, secret) = split_agent_token(&minted.text).unwrap_or_default();
        assert_eq!(selector, minted.selector);
        assert_eq!(secret.len(), 43);
        assert_eq!(split_agent_token(&minted.text[1..]), None);
        assert_eq!(split_agent_token(&minted.text.to_uppercase()), None);
        let delivery = format!("flare_{}", &b64(&random::<32>())[6..]);
        assert_eq!(split_agent_token(&delivery), None);
    }
}
