//! Which one link a sender may ask for a preview of, decided from its
//! spelling alone, and which resolved addresses may be contacted
//! (docs/guidelines/release.md R9; docs/guidelines/text.md T4;
//! docs/guidelines/envelopes.md E3, E11). Nothing here resolves a name or
//! opens a connection: passive checks never contact a resolver.
//!
//! An address is eligible only as absolute HTTPS on the default port to a
//! public DNS name, with no credentials, query or fragment, no obfuscated
//! separator or control character, and no path that looks like it carries
//! a secret: an invite or link window, a sign-in, reset or share token, or
//! an opaque high-entropy segment. Anything else stays sendable as text; a
//! sensitive address is refused whole, never trimmed into another page.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use reqwest::Url;

/// The longest path (with its leading `/`) a preview may request.
const MAX_PATH_BYTES: usize = 512;
/// The most path segments a preview may request.
const MAX_SEGMENTS: usize = 16;
/// The longest DNS name, without a trailing dot.
const MAX_HOST_BYTES: usize = 253;

/// Zones that never name a public site, matched as the last label or the
/// last two.
const RESERVED_ZONES: &[&str] = &[
    "localhost",
    "local",
    "localdomain",
    "internal",
    "intranet",
    "private",
    "corp",
    "home",
    "lan",
    "arpa",
    "test",
    "example",
    "invalid",
    "onion",
    "alt",
    "i2p",
    "home.arpa",
    "example.com",
    "example.net",
    "example.org",
];

/// Flare's own service names: invitations, engagement and link pages carry
/// secrets in their paths or fragments, so none of them is fetched.
const SERVICE_ZONES: &[&str] = &["flareaf.com"];

/// First path segments of invitation, link-window and engagement pages.
const INVITE_SEGMENTS: &[&str] = &["i", "l", "e"];

/// Words that mark a path as an authentication, reset, share or token
/// page, matched against each word of each segment.
const SECRET_WORDS: &[&str] = &[
    "token",
    "tokens",
    "auth",
    "oauth",
    "oauth2",
    "authorize",
    "login",
    "signin",
    "logout",
    "signout",
    "signup",
    "sso",
    "saml",
    "reset",
    "password",
    "passwd",
    "verify",
    "verification",
    "confirm",
    "confirmation",
    "invite",
    "invitation",
    "magic",
    "share",
    "shared",
    "secret",
    "key",
    "apikey",
    "session",
    "callback",
    "unsubscribe",
    "signed",
    "signature",
    "sig",
    "otp",
    "mfa",
    "2fa",
    "credential",
    "credentials",
    "activate",
    "activation",
    "download",
    "private",
    "account",
];

/// An eligible destination: what a preview request names, checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    /// The ASCII host (an IDN in its `xn--` form), lowercase.
    pub host: String,
    /// The exact path requested, starting with `/`, ASCII.
    pub path: String,
}

impl Target {
    /// `https://host`, as the consent shows it.
    pub fn origin(&self) -> String {
        format!("https://{}", self.host)
    }

    /// The whole address requested.
    pub fn url(&self) -> String {
        format!("https://{}{}", self.host, self.path)
    }
}

/// Why a link cannot be previewed; it can still be sent as text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ineligible {
    Scheme,
    Credentials,
    Port,
    Query,
    Host,
    Path,
}

/// `address` (a link the scanner accepted, parsed) as a preview target.
pub(crate) fn eligible(address: &str) -> Result<Target, Ineligible> {
    let url = Url::parse(address).map_err(|_| Ineligible::Scheme)?;
    if url.scheme() != "https" || url.cannot_be_a_base() {
        return Err(Ineligible::Scheme);
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(Ineligible::Credentials);
    }
    if url.port().is_some() {
        return Err(Ineligible::Port);
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(Ineligible::Query);
    }
    // `domain` is `None` for an IP literal, which is never contacted.
    let host = public_name(url.domain().ok_or(Ineligible::Host)?).ok_or(Ineligible::Host)?;
    // The path exactly as the sender spelled it: parsing must change
    // nothing (no dot segment removed, no character escaped), so the page
    // asked for is the page shown.
    let path = url.path();
    if raw_path(address) != Some(path) || !path_allowed(path) {
        return Err(Ineligible::Path);
    }
    Ok(Target {
        host,
        path: path.to_owned(),
    })
}

/// A DNS name that can only be a public site's: two or more letter-digit-
/// hyphen labels, an alphabetic (or `xn--`) top label, outside every
/// reserved, local and Flare zone.
fn public_name(name: &str) -> Option<String> {
    let name = name.to_ascii_lowercase();
    if name.is_empty() || name.len() > MAX_HOST_BYTES || name.ends_with('.') {
        return None;
    }
    let labels: Vec<&str> = name.split('.').collect();
    if labels.len() < 2 {
        return None;
    }
    let label_ok = |label: &&str| {
        (1..=63).contains(&label.len())
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    if !labels.iter().all(label_ok) {
        return None;
    }
    let top = labels[labels.len() - 1];
    if !(top.starts_with("xn--") || top.bytes().all(|b| b.is_ascii_lowercase())) || top.len() < 2 {
        return None;
    }
    let in_zone = |zone: &&str| name == *zone || name.ends_with(&format!(".{zone}"));
    if RESERVED_ZONES.iter().any(in_zone) || SERVICE_ZONES.iter().any(in_zone) {
        return None;
    }
    Some(name)
}

/// A path that names no secret: bounded, only plain or harmlessly escaped
/// characters, no invite segment, no secret word and no opaque segment.
fn path_allowed(path: &str) -> bool {
    if path.len() > MAX_PATH_BYTES || !path.starts_with('/') {
        return false;
    }
    let segments: Vec<&str> = path[1..].split('/').collect();
    if segments.len() > MAX_SEGMENTS {
        return false;
    }
    if segments
        .first()
        .is_some_and(|first| INVITE_SEGMENTS.contains(&first.to_ascii_lowercase().as_str()))
    {
        return false;
    }
    segments.iter().all(|segment| segment_allowed(segment))
}

/// The path of `address` as written, without parsing it: everything from
/// the first `/` after `scheme://authority`, or `/` when there is none.
fn raw_path(address: &str) -> Option<&str> {
    let rest = &address[address.find("://")? + 3..];
    Some(rest.find('/').map_or("/", |at| &rest[at..]))
}

fn segment_allowed(segment: &str) -> bool {
    if segment == "." || segment == ".." {
        return false;
    }
    let bytes = segment.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'%' => {
                let Some(value) = bytes
                    .get(at + 1..at + 3)
                    .and_then(|hex| std::str::from_utf8(hex).ok())
                    .and_then(|hex| u8::from_str_radix(hex, 16).ok())
                else {
                    return false;
                };
                // A hidden separator, control, escape or dot, or a letter,
                // digit or mark written as an escape: an address that means
                // something other than it shows, or hides a word from the
                // checks below. Refused, never decoded into another page.
                if value < 0x20
                    || value == 0x7f
                    || value.is_ascii_alphanumeric()
                    || b"/\\.?#%;@:&=+ -_~".contains(&value)
                {
                    return false;
                }
                decoded.push(value);
                at += 3;
            }
            // A credential delimiter (`key=value`, `user:secret`) joins a
            // keyword to its value past the word checks below: refused.
            b';' | b'@' | b'\\' | b'=' | b':' => return false,
            b if b < 0x21 || b == 0x7f => return false,
            b => {
                decoded.push(b);
                at += 1;
            }
        }
    }
    // The decoded characters are checked before any word: an escape that
    // decodes to broken UTF-8, whitespace, a control or a Unicode format or
    // direction control is refused. The secret, invite and token checks
    // then read the decoded segment.
    let Ok(decoded) = String::from_utf8(decoded) else {
        return false;
    };
    if decoded
        .chars()
        .any(|c| c.is_whitespace() || crate::text::links::hides(c))
    {
        return false;
    }
    let lower = decoded.to_lowercase();
    let words: Vec<&str> = lower
        .split(['-', '_', '.', '~', '+', ',', '!', '%'])
        .filter(|word| !word.is_empty())
        .collect();
    if words.iter().any(|word| SECRET_WORDS.contains(word)) {
        return false;
    }
    !opaque(&lower) && !words.iter().any(|word| opaque_word(word))
}

/// A UUID-shaped segment, with or without its hyphens.
fn opaque(segment: &str) -> bool {
    let hex: String = segment.chars().filter(|c| *c != '-').collect();
    hex.len() == 32 && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A word that reads as a generated token: long and mixing letters with
/// digits, long hex, or simply too long to be a word.
fn opaque_word(word: &str) -> bool {
    let letters = word.bytes().filter(u8::is_ascii_alphabetic).count();
    let digits = word.bytes().filter(u8::is_ascii_digit).count();
    let hex = word.bytes().all(|b| b.is_ascii_hexdigit());
    (word.len() >= 16 && letters > 0 && digits > 0)
        || (word.len() >= 12 && hex && digits >= 3 && letters > 0)
        || (word.len() >= 10 && letters >= 2 && digits >= 4)
        || word.len() >= 32
}

/// Whether every resolved address is globally routable unicast; one
/// private, special, mapped or multicast answer refuses the whole set.
pub(crate) fn all_public(answers: &[IpAddr]) -> bool {
    !answers.is_empty() && answers.iter().all(|ip| public_ip(*ip))
}

pub(crate) fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => public_v4(v4),
        IpAddr::V6(v6) => public_v6(v6),
    }
}

fn public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(a == 0
        || a == 10
        || a == 127
        || (a == 100 && (64..128).contains(&b))
        || (a == 169 && b == 254)
        || (a == 172 && (16..32).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 0 && c == 2)
        || (a == 192 && b == 88 && c == 99)
        || (a == 192 && b == 168)
        || (a == 198 && (18..20).contains(&b))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || a >= 224)
}

fn public_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    // Only global unicast (2000::/3) is ever contacted, outside the
    // special ranges inside it.
    (s[0] & 0xe000) == 0x2000
        && !(s[0] == 0x2001 && s[1] < 0x0200)
        && !(s[0] == 0x2001 && s[1] == 0x0db8)
        && s[0] != 0x2002
        && !(s[0] == 0x3fff && s[1] < 0x1000)
}
