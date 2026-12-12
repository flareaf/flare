//! The request signature profile (docs/guidelines/keys.md K1;
//! ARCHITECTURE.md §5): RFC 9421 with Ed25519, in one shape.
//!
//! `Signature-Input: sig1=("@method" "@target-uri" "content-digest");created=<unix>;keyid="<id>";nonce="<nonce>";alg="ed25519"`
//! (the list is `("@method" "@target-uri")` when there is no body) and
//! `Signature: sig1=:<base64>:`. The signed bytes are one line per covered
//! component, `"@method": POST`, then `"@signature-params": ` and all that
//! follows `sig1=` in `Signature-Input`, joined by `\n`. `parse` reads that
//! shape, and `sign` writes it for the requests this cell sends another
//! (docs/guidelines/cells.md C5); both build the bytes in `base`. A cell's
//! signature also covers `flare-statement-digest`, last in the list: the
//! digest `statement_digest` makes of what the request states. Only `POST
//! /v1/cells/nonces` is signed with no `nonce` parameter; every other
//! request needs one to be spent.

use axum::http::{HeaderMap, HeaderValue, Method, Uri, header};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{Signature, VerifyingKey};

use super::tokens::sha256;
use crate::cell_key::CellKey;

/// How far `created` may be from the server's clock, either way.
pub const MAX_SKEW_SECS: i64 = 60;
/// How long a nonce from `POST /v1/auth/challenges` can be signed with.
pub const NONCE_TTL_SECS: i64 = 300;

pub const CONTENT_DIGEST: &str = "content-digest";
pub const SIGNATURE_INPUT: &str = "signature-input";
const SIGNATURE: &str = "signature";
const WITH_BODY: &str = r#""@method" "@target-uri" "content-digest""#;
const WITHOUT_BODY: &str = r#""@method" "@target-uri""#;
/// The header a cell's signature covers for what the request states.
pub const STATEMENT_DIGEST: &str = "flare-statement-digest";
/// What `flare-statement-digest` covers, in this order (cells.md C5).
const STATED: [&str; 15] = [
    "flare-forwarded-by",
    "flare-authenticated",
    "flare-agent",
    "flare-network",
    "flare-request-id",
    "idempotency-key",
    "authorization",
    "flare-group",
    "flare-pairing-claim",
    "range",
    "prefer",
    "content-type",
    "upload-length",
    "upload-offset",
    "upload-complete",
];

/// A request's signature, read but not yet verified: whose key it names,
/// and the bytes that key must have signed.
pub struct SignedRequest {
    pub keyid: String,
    /// Absent only on a request that asks for nonces.
    pub nonce: Option<String>,
    pub created: i64,
    /// The `flare-statement-digest` the signature covers, if it covers one.
    pub statement: Option<String>,
    signature: [u8; 64],
    base: Vec<u8>,
}

/// Who signs a request this cell sends: its key, the `keyid`, the nonce
/// (none for `POST /v1/cells/nonces`) and the time.
pub struct Signer<'a> {
    pub key: &'a CellKey,
    pub keyid: &'a str,
    pub nonce: Option<&'a str>,
    pub created: i64,
}

/// The header values of a request this cell signs.
pub struct SignedHeaders {
    pub signature_input: String,
    pub signature: String,
    /// Present when the request has a body.
    pub content_digest: Option<String>,
    /// Present when the signature covers what the request states.
    pub statement_digest: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignatureError {
    /// A signature header is absent.
    Missing,
    /// A header is not in the shape above.
    Malformed,
    /// The covered components are not the ones the profile names.
    Components,
    Algorithm,
    /// The request has a body that no `Content-Digest` covers.
    Digest,
    /// `created` is too far from now.
    Stale,
    /// The key did not sign these bytes.
    Invalid,
}

/// The server a request names: the one `Host` header of an HTTP/1.1
/// request; an HTTP/2 request carries it in its URI instead. Two `Host`
/// headers name no server.
pub fn host<'a>(headers: &'a HeaderMap, uri: &'a Uri) -> Option<&'a str> {
    match one(headers, header::HOST.as_str()).ok()? {
        Some(host) => Some(host),
        None => Some(uri.authority()?.as_str()),
    }
}

/// What the client signed as `@target-uri`. TLS ends in front of the
/// program, so the scheme is always `https`.
pub fn target_uri(headers: &HeaderMap, uri: &Uri) -> Option<String> {
    let host = host(headers, uri)?;
    Some(format!("https://{host}{}", uri.path_and_query()?))
}

/// Reads the signature headers of a request and builds the bytes that were
/// signed. A body's bytes are covered through `Content-Digest`, which
/// `auth::digest` has already compared with the body.
pub fn parse(
    method: &Method,
    target_uri: &str,
    headers: &HeaderMap,
) -> Result<SignedRequest, SignatureError> {
    let input = one(headers, SIGNATURE_INPUT)?.ok_or(SignatureError::Missing)?;
    let signature = one(headers, SIGNATURE)?.ok_or(SignatureError::Missing)?;
    let digest = one(headers, CONTENT_DIGEST)?;
    let statement = one(headers, STATEMENT_DIGEST)?;

    let params = input
        .strip_prefix("sig1=")
        .ok_or(SignatureError::Malformed)?;
    let (covered, rest) = params
        .strip_prefix('(')
        .and_then(|list| list.split_once(')'))
        .ok_or(SignatureError::Malformed)?;
    let fields = Fields::parse(rest)?;
    let signature = signature
        .strip_prefix("sig1=:")
        .and_then(|text| text.strip_suffix(':'))
        .and_then(|text| STANDARD.decode(text).ok())
        .and_then(|bytes| <[u8; 64]>::try_from(bytes).ok())
        .ok_or(SignatureError::Malformed)?;

    if fields.alg != "ed25519" {
        return Err(SignatureError::Algorithm);
    }
    let expected = covered_list(digest.is_some(), statement.is_some());
    if covered != expected {
        return Err(SignatureError::Components);
    }
    if digest.is_none() && has_body(headers) {
        return Err(SignatureError::Digest);
    }

    let base = base(method, target_uri, digest, statement, params);

    Ok(SignedRequest {
        keyid: fields.keyid.to_owned(),
        nonce: fields.nonce.map(str::to_owned),
        created: fields.created,
        statement: statement.map(str::to_owned),
        signature,
        base,
    })
}

/// Signs a request with the cell's key in the profile's shape, byte for
/// byte what `parse` reads: the digest of `body` when there is one, the
/// digest of what `statement` states when given, the parameters in their
/// order, and the signature over `base`.
pub fn sign(
    by: &Signer<'_>,
    method: &Method,
    target_uri: &str,
    body: Option<&[u8]>,
    statement: Option<&HeaderMap>,
) -> SignedHeaders {
    let content_digest = body.map(|body| format!("sha-256=:{}:", STANDARD.encode(sha256(body))));
    let statement_digest = statement.map(statement_digest);
    let covered = covered_list(body.is_some(), statement_digest.is_some());
    let (created, keyid) = (by.created, by.keyid);
    let nonce = by
        .nonce
        .map(|nonce| format!(r#";nonce="{nonce}""#))
        .unwrap_or_default();
    let params = format!(r#"({covered});created={created};keyid="{keyid}"{nonce};alg="ed25519""#);
    let base = base(
        method,
        target_uri,
        content_digest.as_deref(),
        statement_digest.as_deref(),
        &params,
    );
    SignedHeaders {
        signature: format!("sig1=:{}:", STANDARD.encode(by.key.sign(&base))),
        signature_input: format!("sig1={params}"),
        content_digest,
        statement_digest,
    }
}

/// What a cell states in `headers`, as `flare-statement-digest` carries it:
/// SHA-256 over each header of `STATED` in its order, each as its length in
/// eight bytes and then its values, each value its length in eight bytes
/// and then its bytes. An absent header is empty. `sign` and the cell that
/// checks a peer's signature both make it here.
pub fn statement_digest(headers: &HeaderMap) -> String {
    let prefixed = |into: &mut Vec<u8>, bytes: &[u8]| {
        let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        into.extend_from_slice(&len.to_be_bytes());
        into.extend_from_slice(bytes);
    };
    let mut stated = Vec::new();
    for name in STATED {
        let mut field = Vec::new();
        for value in headers.get_all(name) {
            prefixed(&mut field, HeaderValue::as_bytes(value));
        }
        prefixed(&mut stated, &field);
    }
    format!("sha-256=:{}:", STANDARD.encode(sha256(&stated)))
}

/// The covered components: with a body its digest, and for a cell what it
/// states, last.
fn covered_list(body: bool, statement: bool) -> String {
    let list = if body { WITH_BODY } else { WITHOUT_BODY };
    if statement {
        format!(r#"{list} "{STATEMENT_DIGEST}""#)
    } else {
        list.to_owned()
    }
}

/// The signed bytes: each covered component on its line, then the
/// parameters, joined by `\n` with none after the last.
fn base(
    method: &Method,
    target_uri: &str,
    digest: Option<&str>,
    statement: Option<&str>,
    params: &str,
) -> Vec<u8> {
    let mut base = format!("\"@method\": {method}\n\"@target-uri\": {target_uri}\n");
    for (name, value) in [(CONTENT_DIGEST, digest), (STATEMENT_DIGEST, statement)] {
        if let Some(value) = value {
            base.push_str(&format!("\"{name}\": {value}\n"));
        }
    }
    base.push_str("\"@signature-params\": ");
    base.push_str(params);
    base.into_bytes()
}

impl SignedRequest {
    /// Whether `key` signed this request within a minute of `now`.
    pub fn verify(&self, key: &[u8; 32], now: i64) -> Result<(), SignatureError> {
        if now.abs_diff(self.created) > MAX_SKEW_SECS.unsigned_abs() {
            return Err(SignatureError::Stale);
        }
        let key = VerifyingKey::from_bytes(key).map_err(|_| SignatureError::Invalid)?;
        key.verify_strict(&self.base, &Signature::from_bytes(&self.signature))
            .map_err(|_| SignatureError::Invalid)
    }
}

/// The parameters after the covered list: `created`, `keyid` and `alg`
/// exactly once, `nonce` at most once, and no other.
struct Fields<'a> {
    created: i64,
    keyid: &'a str,
    nonce: Option<&'a str>,
    alg: &'a str,
}

impl<'a> Fields<'a> {
    fn parse(mut rest: &'a str) -> Result<Fields<'a>, SignatureError> {
        let bad = SignatureError::Malformed;
        let (mut created, mut keyid, mut nonce, mut alg) = (None, None, None, None);
        while !rest.is_empty() {
            let (name, value) = rest
                .strip_prefix(';')
                .and_then(|item| item.split_once('='))
                .ok_or(bad)?;
            // A value is a quoted string or, for `created`, a bare number.
            let (value, quoted, after) = match value.strip_prefix('"') {
                Some(text) => {
                    let (text, after) = text.split_once('"').ok_or(bad)?;
                    (text, true, after)
                }
                None => {
                    let (number, after) = value.split_at(value.find(';').unwrap_or(value.len()));
                    (number, false, after)
                }
            };
            let slot = match (name, quoted) {
                ("created", false) => &mut created,
                ("keyid", true) => &mut keyid,
                ("nonce", true) => &mut nonce,
                ("alg", true) => &mut alg,
                _ => return Err(bad),
            };
            // No escapes: nothing this profile carries needs one.
            if value.is_empty() || value.contains('\\') || slot.replace(value).is_some() {
                return Err(bad);
            }
            rest = after;
        }
        let created = created
            .filter(|digits| digits.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|digits| digits.parse().ok())
            .ok_or(bad)?;
        Ok(Fields {
            created,
            keyid: keyid.ok_or(bad)?,
            nonce,
            alg: alg.ok_or(bad)?,
        })
    }
}

/// The one value of a header. Two values are refused: which of them was
/// signed would be a guess.
pub(crate) fn one<'a>(
    headers: &'a HeaderMap,
    name: &str,
) -> Result<Option<&'a str>, SignatureError> {
    let mut values = headers.get_all(name).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(SignatureError::Malformed);
    }
    value
        .to_str()
        .map(Some)
        .map_err(|_| SignatureError::Malformed)
}

fn has_body(headers: &HeaderMap) -> bool {
    let lengths = headers.get_all(header::CONTENT_LENGTH);
    headers.contains_key(header::TRANSFER_ENCODING)
        || lengths.iter().any(|length| length.as_bytes() != b"0")
}

#[cfg(test)]
mod tests;
