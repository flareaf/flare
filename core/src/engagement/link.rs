//! The engagement link: a bearer token for one cell and the bundle's key,
//! both in the fragment no web server receives (docs/guidelines/envelopes.md
//! E5, E7; docs/guidelines/keys.md K3, K13; contracts/engagement.json `link`).

use percent_encoding::{percent_decode_str, utf8_percent_encode};

use crate::codec::{b64url, sha256, unb64url};
use crate::invite::TOKEN;
use crate::tokens::ContactToken;

/// `<selector>@<host>/<secret>`: the selector the cell minted, the host of
/// the cell that holds the invite, and the secret's 32 bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngagementToken {
    pub selector: String,
    pub host: String,
    pub secret: [u8; 32],
}

impl EngagementToken {
    /// The selector and host as for a contact token; the secret exactly 32
    /// bytes in base64url without padding.
    pub fn parse(text: &str) -> Option<EngagementToken> {
        let token = ContactToken::parse(text)?;
        let secret = unb64url(&token.secret).and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())?;
        Some(EngagementToken {
            selector: token.selector,
            host: token.host,
            secret,
        })
    }

    /// The token as it travels, and as `Authorization: Bearer` sends it.
    pub fn text(&self) -> String {
        format!("{}@{}/{}", self.selector, self.host, self.secret_text())
    }

    pub fn secret_text(&self) -> String {
        b64url(&self.secret)
    }

    /// K13: what the cell is given, SHA-256 of the secret's text (K3).
    pub fn secret_hash(&self) -> String {
        b64url(&sha256(self.secret_text().as_bytes()))
    }

    /// K13: the room's `seat` for this secret.
    pub fn seat(&self) -> [u8; 32] {
        super::wire::seat(&self.secret)
    }
}

/// The link the sponsor shares, `t` first.
pub fn link(server: &str, token: &EngagementToken, key: &[u8; 32]) -> String {
    let token = utf8_percent_encode(&token.text(), TOKEN).to_string();
    format!("https://{server}/e#t={token}&k={}", b64url(key))
}

/// Reads an `/e` fragment: `t` and `k` in either order, other keys ignored.
/// Anything else in `t` or `k`, or either missing, is not an engagement.
pub(crate) fn read_fragment(fragment: &str) -> Option<(EngagementToken, [u8; 32])> {
    let mut token = None;
    let mut key = None;
    for pair in fragment.split('&') {
        let Some((name, value)) = pair.split_once('=') else {
            continue;
        };
        let value = percent_decode_str(value).decode_utf8().ok()?;
        match name {
            "t" => token = Some(EngagementToken::parse(&value)?),
            "k" => key = Some(unb64url(&value).and_then(|key| <[u8; 32]>::try_from(key).ok())?),
            _ => {}
        }
    }
    Some((token?, key?))
}
