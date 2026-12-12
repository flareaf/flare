//! The fixed-size v1 HPKE envelope for a request to connect
//! (ARCHITECTURE.md D4; docs/guidelines/delivery.md D10; roadmap decision 27).

use zeroize::Zeroizing;

use crate::{net::handles::valid_handle, seal, tokens::ContactToken};

const INFO: &[u8] = b"flare request v1";
const VERSION: u8 = 1;
const SEALED: usize = 512;
const PLAIN: usize = SEALED - seal::OVERHEAD;
const FIELDS: usize = 1 + 32 + 1 + 2;

pub(super) struct Opened {
    pub(super) identity: [u8; 32],
    pub(super) handle: String,
    pub(super) token: ContactToken,
}

pub(super) fn seal_request(
    to: &[u8; 32],
    me: &[u8; 32],
    handle: &str,
    token: &ContactToken,
) -> Option<Vec<u8>> {
    if !valid_handle(handle) {
        return None;
    }
    // Check the wire budget before formatting the token or allocating plaintext.
    let token_len = token
        .selector
        .len()
        .checked_add(token.host.len())?
        .checked_add(token.secret.len())?
        .checked_add(2)?; // '@' and '/'
    if token_len > PLAIN - FIELDS - handle.len() {
        return None;
    }

    let token = Zeroizing::new(token.text());
    let mut plain = Zeroizing::new(Vec::with_capacity(PLAIN));
    plain.push(VERSION);
    plain.extend_from_slice(me);
    plain.push(u8::try_from(handle.len()).ok()?);
    plain.extend_from_slice(handle.as_bytes());
    plain.extend_from_slice(&u16::try_from(token_len).ok()?.to_be_bytes());
    plain.extend_from_slice(token.as_bytes());
    plain.resize(PLAIN, 0);
    seal::seal_to(to, INFO, &plain)
}

pub(super) fn open_request(scalar: &[u8; 32], sealed: &[u8]) -> Option<Opened> {
    if sealed.len() != SEALED {
        return None;
    }
    let plain = seal::open_with_scalar(scalar, INFO, sealed)?;
    if plain.len() != PLAIN {
        return None;
    }

    let (&version, rest) = plain.split_first()?;
    if version != VERSION {
        return None;
    }
    let (identity, rest) = rest.split_at_checked(32)?;
    let (&handle_len, rest) = rest.split_first()?;
    let (handle, rest) = rest.split_at_checked(usize::from(handle_len))?;
    let handle = str::from_utf8(handle).ok().filter(|h| valid_handle(h))?;
    let (length, rest) = rest.split_at_checked(2)?;
    let token_len = u16::from_be_bytes(length.try_into().ok()?);
    let (token, padding) = rest.split_at_checked(usize::from(token_len))?;
    if padding.iter().any(|&byte| byte != 0) {
        return None;
    }
    let token = ContactToken::parse(str::from_utf8(token).ok()?)?;
    Some(Opened {
        identity: identity.try_into().ok()?,
        handle: handle.to_owned(),
        token,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;

    fn token() -> ContactToken {
        ContactToken {
            selector: "sel".to_owned(),
            host: "cell:4181".to_owned(),
            secret: "secret".to_owned(),
        }
    }

    #[test]
    fn a_request_seals_to_exactly_512_bytes() -> Result<(), &'static str> {
        let key = SigningKey::from_bytes(&[7; 32]);
        let public = key.verifying_key().to_bytes();
        let identity = [9; 32];
        let sealed = seal_request(&public, &identity, "ana", &token()).ok_or("seal failed")?;
        assert_eq!(sealed.len(), 512);
        let plain = seal::open_with(&key, b"flare request v1", &sealed).ok_or("open failed")?;
        assert_eq!(plain.len(), 464);
        assert_eq!(plain[0], 1);
        assert_eq!(plain[1..33], identity);
        let fields = b"\x03ana\x00\x14sel@cell:4181/secret";
        let (encoded, padding) = plain[33..].split_at(fields.len());
        assert_eq!(encoded, fields);
        assert!(padding.iter().all(|&byte| byte == 0));
        Ok(())
    }

    #[test]
    fn a_request_opens_with_its_key_only() -> Result<(), &'static str> {
        let key = SigningKey::from_bytes(&[7; 32]);
        let other = SigningKey::from_bytes(&[8; 32]);
        let token = token();
        let identity = [9; 32];
        let sealed = seal_request(&key.verifying_key().to_bytes(), &identity, "ana", &token)
            .ok_or("seal failed")?;
        assert!(open_request(&other.to_scalar_bytes(), &sealed).is_none());
        let opened = open_request(&key.to_scalar_bytes(), &sealed).ok_or("open failed")?;
        assert_eq!(opened.identity, identity);
        assert_eq!(opened.handle, "ana");
        assert!(opened.token == token);
        Ok(())
    }

    #[test]
    fn a_long_token_does_not_fit() -> Result<(), &'static str> {
        let key = SigningKey::from_bytes(&[7; 32]);
        let public = key.verifying_key().to_bytes();
        let mut token = token();
        // 425 token bytes fill the plaintext exactly with a three-byte handle.
        token.secret = "a".repeat(411);
        let sealed = seal_request(&public, &[9; 32], "ana", &token).ok_or("exact fit refused")?;
        let opened =
            open_request(&key.to_scalar_bytes(), &sealed).ok_or("exact fit did not open")?;
        assert!(opened.token == token);
        token.secret.push('a');
        assert!(seal_request(&public, &[9; 32], "ana", &token).is_none());
        Ok(())
    }

    #[test]
    fn padding_that_is_not_zero_is_refused() -> Result<(), &'static str> {
        let key = SigningKey::from_bytes(&[7; 32]);
        let public = key.verifying_key().to_bytes();
        let sealed = seal_request(&public, &[9; 32], "ana", &token()).ok_or("seal failed")?;
        let mut plain = seal::open_with(&key, INFO, &sealed).ok_or("open failed")?;
        plain[PLAIN - 1] = 1;
        let sealed = seal::seal_to(&public, INFO, &plain).ok_or("seal failed")?;
        assert!(open_request(&key.to_scalar_bytes(), &sealed).is_none());
        Ok(())
    }
}
