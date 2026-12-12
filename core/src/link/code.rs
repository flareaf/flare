//! The link QR carries an addressed window and display hints, never a routing
//! URL (docs/guidelines/envelopes.md E3, E5; docs/guidelines/keys.md K8).

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};

use crate::codec::b64url;
use crate::outcome::DeviceOs;
use crate::text::clean_name;

const UNRESERVED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WindowId(String);

impl WindowId {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        address_host(text)?;
        Some(Self(text.to_owned()))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn host(&self) -> &str {
        &self.0[27..]
    }
}

pub(crate) fn address_host(text: &str) -> Option<&str> {
    let (local, host) = text.split_once('@')?;
    // 128 bits in 26 digits: the last digit has two zero padding bits.
    let [head @ .., last] = local.as_bytes() else {
        return None;
    };
    (head.len() == 25
        && head
            .iter()
            .all(|b| b.is_ascii_lowercase() || (b'2'..=b'7').contains(b))
        && b"aeimquy4".contains(last)
        && valid_host(host))
    .then_some(host)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LinkCode {
    pub server: String,
    pub window_id: WindowId,
    pub device_key: [u8; 32],
    pub name: String,
    pub os: DeviceOs,
}

impl LinkCode {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let (place, fragment) = text.trim().strip_prefix("https://")?.split_once('#')?;
        let server = place.strip_suffix("/l")?;
        if !valid_host(server) {
            return None;
        }
        let (mut window_id, mut device_key, mut name, mut os) = (None, None, None, None);
        for pair in fragment.split('&') {
            let (key, value) = pair.split_once('=')?;
            let value = decode_value(value)?;
            match key {
                "w" if window_id.is_none() => window_id = Some(WindowId::parse(&value)?),
                "k" if device_key.is_none() => {
                    let mut bytes = [0; 32];
                    if value.len() != 43
                        || URL_SAFE_NO_PAD
                            .decode_slice(value.as_bytes(), &mut bytes)
                            .ok()?
                            != bytes.len()
                    {
                        return None;
                    }
                    device_key = Some(bytes);
                }
                "n" if name.is_none() => name = Some(clean_name(&value)?),
                "o" if os.is_none() && !value.is_empty() => os = Some(DeviceOs::hint(&value)),
                _ => return None,
            }
        }
        Some(Self {
            server: server.to_owned(),
            window_id: window_id?,
            device_key: device_key?,
            name: name?,
            os: os?,
        })
    }

    pub(crate) fn encode(&self) -> Option<String> {
        if !valid_host(&self.server) {
            return None;
        }
        let name = clean_name(&self.name)?;
        Some(format!(
            "https://{}/l#w={}&k={}&n={}&o={}",
            self.server,
            utf8_percent_encode(self.window_id.as_str(), UNRESERVED),
            b64url(&self.device_key),
            utf8_percent_encode(&name, UNRESERVED),
            self.os.as_str(),
        ))
    }
}

pub(crate) fn valid_host(host: &str) -> bool {
    let domain = if let Some((domain, port)) = host.split_once(':') {
        if port.starts_with('0')
            || !port.bytes().all(|b| b.is_ascii_digit())
            || port.parse::<u16>().is_err()
        {
            return false;
        }
        domain
    } else {
        host
    };
    domain.len() <= 253
        && domain.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

fn decode_value(mut rest: &str) -> Option<std::borrow::Cow<'_, str>> {
    let text = rest;
    while let Some((plain, escape)) = rest.split_once('%') {
        if !unreserved(plain)
            || !escape
                .as_bytes()
                .get(..2)?
                .iter()
                .all(u8::is_ascii_hexdigit)
        {
            return None;
        }
        rest = &escape[2..];
    }
    if !unreserved(rest) {
        return None;
    }
    percent_decode_str(text).decode_utf8().ok()
}

fn unreserved(text: &str) -> bool {
    text.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaae@localhost:4181";

    fn code() -> Option<LinkCode> {
        Some(LinkCode {
            server: "localhost:4181".to_owned(),
            window_id: WindowId::parse(ID)?,
            device_key: [7; 32],
            name: "Ana & 子".to_owned(),
            os: DeviceOs::Ios,
        })
    }

    #[test]
    fn the_complete_window_address_round_trips() -> Result<(), &'static str> {
        let code = code().ok_or("invalid fixture")?;
        let text = code.encode().ok_or("invalid code")?;
        assert!(text.starts_with(
            "https://localhost:4181/l#w=aaaaaaaaaaaaaaaaaaaaaaaaae%40localhost%3A4181&k="
        ));
        assert_eq!(LinkCode::parse(&text), Some(code));
        Ok(())
    }

    #[test]
    fn malformed_codes_are_refused_but_future_os_values_are_hints() -> Result<(), &'static str> {
        let text = code()
            .and_then(|code| code.encode())
            .ok_or("invalid fixture")?;
        for bad in [
            format!("{text}&n=duplicate"),
            format!("{text}&extra=1"),
            text.replace("&o=ios", ""),
            text.replace("&o=ios", "&o=%GG"),
            text.replace("/l#", "/x/../l#"),
            text.replace("/l#", "/l?q=1#"),
            text.replace("https://", "https://user@"),
            text.replace("ae%40", "ab%40"),
            text.replace("%3A4181", "%2F4181"),
        ] {
            assert!(LinkCode::parse(&bad).is_none(), "accepted {bad}");
        }
        assert_eq!(
            LinkCode::parse(&text.replace("&o=ios", "&o=future")).map(|code| code.os),
            Some(DeviceOs::Unknown),
        );
        Ok(())
    }
}
