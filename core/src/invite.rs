//! Invite links and the codes a scanner may meet. An invite carries a contact
//! token and the name of the person who made it, both in the URL fragment,
//! which no web server receives (ARCHITECTURE.md D4, D12;
//! docs/guidelines/envelopes.md E5, E7).
//!
//! `https://<server>/i#t=<token>&n=<name>` is an invite. `https://<server>/l#…`
//! is reserved for linking a device: the scanner that reads invites names it
//! and does nothing with it (wireframe 3.3). `https://<server>/e#…`, or
//! `flare://e#…` handed over from the web lander, is an engagement link.

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};

use crate::engagement::{EngagementToken, read_fragment};
use crate::text::clean_name;
use crate::tokens::ContactToken;

/// What `n` may leave unencoded: RFC 3986's unreserved characters.
const NAME: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');
/// A token keeps `@` and `/` readable.
pub(crate) const TOKEN: &AsciiSet = &NAME.remove(b'@').remove(b'/');

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Code {
    /// Someone's invite. `name` is what the link says: untrusted.
    Contact {
        token: ContactToken,
        name: Option<String>,
    },
    DeviceLink,
    /// An engagement link: the bearer token for its cell and the bundle's
    /// key. Neither is sent anywhere but the token to the cell it names.
    Engagement {
        token: EngagementToken,
        key: [u8; 32],
    },
    Unknown,
}

/// The link a person shares.
pub fn link(server: &str, token: &ContactToken, name: &str) -> String {
    let token = utf8_percent_encode(&token.text(), TOKEN).to_string();
    let name = utf8_percent_encode(name, NAME).to_string();
    format!("https://{server}/i#t={token}&n={name}")
}

/// Names what a scanned or pasted text is.
pub fn read(text: &str) -> Code {
    let text = text.trim();
    if let Some(rest) = text.strip_prefix("flare://") {
        return match rest.split_once('#') {
            Some(("e", fragment)) => engagement(fragment),
            _ => Code::Unknown,
        };
    }
    let Some(rest) = text.strip_prefix("https://") else {
        return Code::Unknown;
    };
    let Some((place, fragment)) = rest.split_once('#') else {
        return Code::Unknown;
    };
    let Some((host, path)) = place.split_once('/') else {
        return Code::Unknown;
    };
    if host.is_empty() {
        return Code::Unknown;
    }
    match path {
        "l" => Code::DeviceLink,
        "i" => contact(fragment),
        "e" => engagement(fragment),
        _ => Code::Unknown,
    }
}

fn engagement(fragment: &str) -> Code {
    read_fragment(fragment).map_or(Code::Unknown, |(token, key)| Code::Engagement {
        token,
        key,
    })
}

fn contact(fragment: &str) -> Code {
    let mut token = None;
    let mut name = None;
    for pair in fragment.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        let Ok(value) = percent_decode_str(value).decode_utf8() else {
            return Code::Unknown;
        };
        match key {
            "t" => token = ContactToken::parse(&value),
            "n" => name = clean_name(&value),
            _ => {}
        }
    }
    match token {
        Some(token) => Code::Contact { token, name },
        None => Code::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_reads_back_as_the_same_invite() {
        let token = ContactToken::generate("eu1.flareaf.com");
        let made = link("flareaf.com", &token, "Ana & Ben = 2");
        assert!(made.starts_with("https://flareaf.com/i#t="));
        assert_eq!(
            read(&format!("  {made}\n")),
            Code::Contact {
                token,
                name: Some("Ana & Ben = 2".to_owned())
            }
        );
    }

    #[test]
    fn other_codes_are_named_and_not_read_as_invites() {
        assert_eq!(read("https://flareaf.com/l#abc"), Code::DeviceLink);
        assert_eq!(read("http://flareaf.com/i#t=a@b/c"), Code::Unknown);
        assert_eq!(read("https://flareaf.com/i#n=Ana"), Code::Unknown);
        assert_eq!(read("https://flareaf.com/x#t=a@b/c"), Code::Unknown);
        assert_eq!(read("WIFI:S:home;T:WPA;P:pw;;"), Code::Unknown);
    }
}
