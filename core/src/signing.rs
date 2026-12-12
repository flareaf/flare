//! Request signatures: RFC 9421 with Ed25519 over the method, the target URI,
//! the body's digest and a nonce the cell gave out, in the shapes
//! contracts/signature.json fixes (docs/guidelines/keys.md K1).

use std::fmt::Write;

use crate::codec::{b64std, sha256};
use ed25519_dalek::{Signer, SigningKey};

/// The three headers a signed request carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signed {
    pub signature_input: String,
    pub signature: String,
    /// `Content-Digest`, present exactly when the request has a body.
    pub content_digest: Option<String>,
}

/// The `@target-uri` a cell checks: `https://`, the host it serves as, then
/// the path and query. Also for a local cell reached over plain HTTP.
pub fn target_uri(host: &str, path_and_query: &str) -> String {
    format!("https://{host}{path_and_query}")
}

/// Signs one request. `keyid` is the device id, the device key in base64url
/// while it registers.
pub fn sign_request(
    key: &SigningKey,
    keyid: &str,
    method: &str,
    target_uri: &str,
    body: Option<&[u8]>,
    (created, nonce): (u64, &str),
) -> Signed {
    let content_digest = body.map(|bytes| format!("sha-256=:{}:", b64std(&sha256(bytes))));
    let mut params = String::from(r#"("@method" "@target-uri""#);
    if content_digest.is_some() {
        params.push_str(r#" "content-digest""#);
    }
    let _ = write!(
        params,
        r#");created={created};keyid="{keyid}";nonce="{nonce}";alg="ed25519""#
    );
    let mut base = format!("\"@method\": {method}\n\"@target-uri\": {target_uri}\n");
    if let Some(digest) = &content_digest {
        base.push_str("\"content-digest\": ");
        base.push_str(digest);
        base.push('\n');
    }
    base.push_str("\"@signature-params\": ");
    base.push_str(&params);
    let signature = key.sign(base.as_bytes()).to_bytes();
    Signed {
        signature_input: format!("sig1={params}"),
        signature: format!("sig1=:{}:", b64std(&signature)),
        content_digest,
    }
}
