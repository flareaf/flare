//! Addresses and typed ids (docs/guidelines/cells.md C1, C2, C3;
//! ARCHITECTURE.md D13): the only parser and printer of `local@host`. No
//! other module splits an id on `@` or builds one from its parts.

use std::fmt;
use std::str::FromStr;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::RngCore;
use rand::rngs::OsRng;

use crate::config::Config;

/// The digits of a new id: lowercase base32 (RFC 4648), without padding.
const BASE32: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
/// 16 bytes as base32 digits: 128 bits in fives, the last digit carrying 3.
const ID_LEN: usize = 26;

/// `local@host`: something a cell holds, and the cell that is its home.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Address {
    local: String,
    host: String,
}

/// Why a text is not an address, or not an id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddressError {
    MissingHost,
    EmptyLocal,
    EmptyHost,
    BadLocal,
    BadHost,
    BadId,
}

impl fmt::Display for AddressError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            AddressError::MissingHost => "an address is local@host: the host is missing",
            AddressError::EmptyLocal => "the part before '@' is empty",
            AddressError::EmptyHost => "the host is empty",
            AddressError::BadLocal => "the part before '@' holds '@', '/' or a space",
            AddressError::BadHost => "the host holds more than a-z, 0-9, '.', '-' and ':'",
            AddressError::BadId => "the part before '@' is not an id",
        })
    }
}

impl std::error::Error for AddressError {}

impl Address {
    pub fn new(local: &str, host: &str) -> Result<Address, AddressError> {
        if local.is_empty() {
            return Err(AddressError::EmptyLocal);
        }
        if local.contains(|c: char| c == '@' || c == '/' || c.is_whitespace()) {
            return Err(AddressError::BadLocal);
        }
        if host.is_empty() {
            return Err(AddressError::EmptyHost);
        }
        if !is_host(host) {
            return Err(AddressError::BadHost);
        }
        Ok(Address {
            local: local.to_owned(),
            host: host.to_owned(),
        })
    }

    pub fn local(&self) -> &str {
        &self.local
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    /// Whether this cell is the address's home (C2).
    pub fn is_local(&self, config: &Config) -> bool {
        self.host == config.cell_host
    }

    /// Whether the local part is a canonical reference: 32 bytes as
    /// base64url without padding, the only text that decodes to them
    /// (what `NewGroup.member_ref` takes).
    pub fn is_reference(&self) -> bool {
        let mut bytes = [0; 32];
        self.local.len() == 43
            && matches!(
                URL_SAFE_NO_PAD.decode_slice(&self.local, &mut bytes),
                Ok(32)
            )
    }
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}@{}", self.local, self.host)
    }
}

impl FromStr for Address {
    type Err = AddressError;

    /// Splits at the last `@`: a host never holds one.
    fn from_str(text: &str) -> Result<Address, AddressError> {
        let (local, host) = text.rsplit_once('@').ok_or(AddressError::MissingHost)?;
        Address::new(local, host)
    }
}

/// Whether `text` can be the host of an address: lowercase letters, digits,
/// `.`, `-` and `:` (a port). A cell's own name obeys it too, or the cell
/// could not make an id.
pub fn is_host(text: &str) -> bool {
    let allowed =
        |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-' | b':');
    !text.is_empty() && text.bytes().all(allowed)
}

/// The local part of a new id (C3).
pub fn random_local() -> String {
    let mut bytes = [0u8; 16];
    OsRng.fill_bytes(&mut bytes);
    base32(&bytes)
}

fn is_id(local: &str) -> bool {
    local.len() == ID_LEN && local.bytes().all(|b| BASE32.contains(&b))
}

/// Base32 without padding: a last digit that is short of five bits is
/// filled with zeros.
fn base32(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 8 / 5 + 1);
    let mut buffer: u32 = 0;
    let mut bits = 0;
    for &byte in bytes {
        buffer = (buffer << 8) | u32::from(byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(digit(buffer >> bits));
        }
    }
    if bits > 0 {
        out.push(digit(buffer << (5 - bits)));
    }
    out
}

fn digit(value: u32) -> char {
    char::from(BASE32[(value & 31) as usize])
}

/// One type per kind of id, so a group's id cannot be passed where a
/// device's is wanted. They all behave the same. A mailbox is not here: it
/// is a row number that never leaves the server.
macro_rules! address_id {
    ($($name:ident),+) => {$(
        #[derive(Debug, Clone, PartialEq, Eq, Hash)]
        pub struct $name(Address);

        impl $name {
            /// A new id whose home is `host`.
            pub fn new(host: &str) -> Result<Self, AddressError> {
                Address::new(&random_local(), host).map(Self)
            }

            pub fn address(&self) -> &Address {
                &self.0
            }

            pub fn is_local(&self, config: &Config) -> bool {
                self.0.is_local(config)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }

        impl FromStr for $name {
            type Err = AddressError;

            fn from_str(text: &str) -> Result<Self, AddressError> {
                let address: Address = text.parse()?;
                if is_id(address.local()) {
                    Ok(Self(address))
                } else {
                    Err(AddressError::BadId)
                }
            }
        }

        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_str(self)
            }
        }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let text = <String as serde::Deserialize>::deserialize(deserializer)?;
                text.parse().map_err(serde::de::Error::custom)
            }
        }
    )+};
}

address_id!(
    DeviceId, GroupId, AgentId, BlobId, UploadId, PairingId, WindowId
);

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::*;

    type Outcome = Result<(), Box<dyn Error>>;

    fn parse(text: &str) -> Result<Address, AddressError> {
        text.parse()
    }

    #[test]
    fn address_round_trips() -> Result<(), AddressError> {
        let address = parse("abc@eu1.flareaf.com")?;
        assert_eq!(address.local(), "abc");
        assert_eq!(address.host(), "eu1.flareaf.com");
        assert_eq!(address.to_string(), "abc@eu1.flareaf.com");
        assert_eq!(parse("abc@127.0.0.1:4181")?.host(), "127.0.0.1:4181");
        Ok(())
    }

    #[test]
    fn splits_at_the_last_at_sign() {
        // Split at the first `@` and the host `b@host` would be refused.
        assert_eq!(parse("a@b@host"), Err(AddressError::BadLocal));
    }

    #[test]
    fn rejects_a_missing_host() {
        assert_eq!(parse("abc"), Err(AddressError::MissingHost));
    }

    #[test]
    fn rejects_an_empty_host() {
        assert_eq!(parse("abc@"), Err(AddressError::EmptyHost));
    }

    #[test]
    fn rejects_an_empty_local() {
        assert_eq!(parse("@host"), Err(AddressError::EmptyLocal));
    }

    #[test]
    fn rejects_a_host_with_a_slash_or_upper_case() {
        assert_eq!(parse("abc@host/path"), Err(AddressError::BadHost));
        assert_eq!(parse("abc@Host"), Err(AddressError::BadHost));
        assert_eq!(parse("a b@host"), Err(AddressError::BadLocal));
    }

    #[test]
    fn base32_follows_rfc_4648() {
        assert_eq!(base32(b""), "");
        assert_eq!(base32(b"f"), "my");
        assert_eq!(base32(b"fo"), "mzxq");
        assert_eq!(base32(b"foobar"), "mzxw6ytboi");
        assert_eq!(base32(&[0xff; 16]), "77777777777777777777777774");
    }

    #[test]
    fn new_id_is_26_base32_characters() -> Result<(), AddressError> {
        let id = DeviceId::new("eu1.test")?;
        let local = id.address().local();
        assert_eq!(local.len(), 26);
        assert!(local.bytes().all(|b| BASE32.contains(&b)));
        assert_eq!(id.address().host(), "eu1.test");
        Ok(())
    }

    #[test]
    fn two_new_ids_differ() -> Result<(), AddressError> {
        assert_ne!(GroupId::new("eu1.test")?, GroupId::new("eu1.test")?);
        Ok(())
    }

    #[test]
    fn id_round_trips_through_text_and_json() -> Outcome {
        let id = BlobId::new("eu1.test")?;
        assert_eq!(id.to_string().parse::<BlobId>()?, id);
        let json = serde_json::to_string(&id)?;
        assert_eq!(json, format!("\"{id}\""));
        assert_eq!(serde_json::from_str::<BlobId>(&json)?, id);
        assert!(serde_json::from_str::<BlobId>("\"abc@eu1.test\"").is_err());
        Ok(())
    }

    #[test]
    fn id_refuses_a_local_that_is_not_an_id() {
        let short = "abc@eu1.test".parse::<DeviceId>();
        assert_eq!(short.err(), Some(AddressError::BadId));
        // 26 characters, but `1` is not a base32 digit.
        let digit = "abcdefghijklmnopqrstuvwxy1@eu1.test".parse::<DeviceId>();
        assert_eq!(digit.err(), Some(AddressError::BadId));
        let no_host = "abcdefghijklmnopqrstuvwxyz".parse::<DeviceId>();
        assert_eq!(no_host.err(), Some(AddressError::MissingHost));
    }

    #[test]
    fn is_local_compares_the_cell_host() -> Outcome {
        let config =
            Config::from_lookup(|name| (name == "FLARE_CELL_HOST").then(|| "eu1.test".to_owned()))?;
        assert!(parse("abc@eu1.test")?.is_local(&config));
        assert!(!parse("abc@eu2.test")?.is_local(&config));
        assert!(WindowId::new("eu1.test")?.is_local(&config));
        assert!(!WindowId::new("eu2.test")?.is_local(&config));
        Ok(())
    }
}
