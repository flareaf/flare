//! Tests of the request signature profile (docs/guidelines/keys.md K1): the
//! one shape that is read, and each shape that is refused. Signatures that
//! verify are in `server/tests/vectors.rs`, against `contracts/`.

use axum::http::HeaderValue;
use axum::http::header::InvalidHeaderValue;

use super::*;

const URI: &str = "https://cell.test/v1/devices";
const FIELDS: &str = r#";created=1767225600;keyid="device@cell.test";nonce="n0nce";alg="ed25519""#;

/// Headers with `Signature-Input: sig1=<input>` and a signature of 64
/// zero bytes: enough to parse, never enough to verify.
fn headers(
    input: &str,
    more: &[(&'static str, &'static str)],
) -> Result<HeaderMap, InvalidHeaderValue> {
    let mut headers = HeaderMap::new();
    headers.insert(
        SIGNATURE_INPUT,
        HeaderValue::from_str(&format!("sig1={input}"))?,
    );
    let signature = format!("sig1=:{}:", STANDARD.encode([0u8; 64]));
    headers.insert(SIGNATURE, HeaderValue::from_str(&signature)?);
    for (name, value) in more {
        headers.insert(*name, HeaderValue::from_static(value));
    }
    Ok(headers)
}

fn refusal(
    input: &str,
    more: &[(&'static str, &'static str)],
) -> Result<Option<SignatureError>, InvalidHeaderValue> {
    Ok(parse(&Method::POST, URI, &headers(input, more)?).err())
}

#[test]
fn reads_the_profile_and_builds_the_signed_bytes() -> Result<(), Box<dyn std::error::Error>> {
    let digest = [(CONTENT_DIGEST, "sha-256=:abc=:"), ("content-length", "2")];
    let input = format!("({WITH_BODY}){FIELDS}");
    let signed = parse(&Method::POST, URI, &headers(&input, &digest)?)
        .map_err(|error| format!("the profile's own shape was refused: {error:?}"))?;
    assert_eq!(signed.keyid, "device@cell.test");
    assert_eq!(signed.nonce.as_deref(), Some("n0nce"));
    assert_eq!(signed.created, 1_767_225_600);
    let base = format!(
        "\"@method\": POST\n\"@target-uri\": {URI}\n\"content-digest\": sha-256=:abc=:\n\"@signature-params\": {input}"
    );
    assert_eq!(signed.base, base.into_bytes());
    // The signature is zeros, so it parses and does not verify.
    assert_eq!(
        signed.verify(&[0u8; 32], 1_767_225_600),
        Err(SignatureError::Invalid)
    );
    assert_eq!(
        signed.verify(&[0u8; 32], 1_767_225_661),
        Err(SignatureError::Stale)
    );
    Ok(())
}

#[test]
fn refuses_a_missing_header() -> Result<(), InvalidHeaderValue> {
    let mut headers = headers(&format!("({WITHOUT_BODY}){FIELDS}"), &[])?;
    headers.remove(SIGNATURE);
    assert_eq!(
        parse(&Method::GET, URI, &headers).err(),
        Some(SignatureError::Missing)
    );
    assert_eq!(
        parse(&Method::GET, URI, &HeaderMap::new()).err(),
        Some(SignatureError::Missing)
    );
    Ok(())
}

#[test]
fn refuses_another_covered_list() -> Result<(), InvalidHeaderValue> {
    let components = Some(SignatureError::Components);
    let digest = [(CONTENT_DIGEST, "sha-256=:abc=:")];
    // The digest is sent and not covered.
    assert_eq!(
        refusal(&format!("({WITHOUT_BODY}){FIELDS}"), &digest)?,
        components
    );
    // The digest is covered and not sent.
    assert_eq!(refusal(&format!("({WITH_BODY}){FIELDS}"), &[])?, components);
    assert_eq!(refusal(&format!("(\"@method\"){FIELDS}"), &[])?, components);
    Ok(())
}

#[test]
fn refuses_another_algorithm() -> Result<(), InvalidHeaderValue> {
    let fields = FIELDS.replace("ed25519", "hmac-sha256");
    let refused = refusal(&format!("({WITHOUT_BODY}){fields}"), &[])?;
    assert_eq!(refused, Some(SignatureError::Algorithm));
    Ok(())
}

#[test]
fn refuses_a_body_without_a_digest() -> Result<(), InvalidHeaderValue> {
    let input = format!("({WITHOUT_BODY}){FIELDS}");
    let digest = Some(SignatureError::Digest);
    assert_eq!(refusal(&input, &[("content-length", "2")])?, digest);
    assert_eq!(
        refusal(&input, &[("transfer-encoding", "chunked")])?,
        digest
    );
    assert_eq!(refusal(&input, &[("content-length", "0")])?, None);
    Ok(())
}

#[test]
fn refuses_parameters_out_of_shape() -> Result<(), InvalidHeaderValue> {
    let malformed = Some(SignatureError::Malformed);
    let list = format!("({WITHOUT_BODY})");
    for fields in [
        format!(r#"{FIELDS};nonce="again""#),
        format!(r#"{FIELDS};tag="extra""#),
        FIELDS.replace("created=1767225600", r#"created="1767225600""#),
        FIELDS.replace("created=1767225600", "created=-5"),
        FIELDS.replace(r#"alg="ed25519""#, "alg=ed25519"),
        FIELDS.replace("n0nce", ""),
    ] {
        assert_eq!(
            refusal(&format!("{list}{fields}"), &[])?,
            malformed,
            "{fields}"
        );
    }
    assert_eq!(refusal(&format!("{WITHOUT_BODY}{FIELDS}"), &[])?, malformed);
    // No nonce parses, and is refused where one is spent.
    let without = FIELDS.replace(r#";nonce="n0nce""#, "");
    let signed = parse(
        &Method::GET,
        URI,
        &headers(&format!("{list}{without}"), &[])?,
    );
    assert!(signed.is_ok_and(|signed| signed.nonce.is_none()));
    Ok(())
}

#[test]
fn target_uri_is_https_and_the_server_the_request_names() {
    let expected = Some("https://cell.test/v1/mailbox?after=7");
    let mut headers = HeaderMap::new();
    let uri = Uri::from_static("/v1/mailbox?after=7");
    assert_eq!(target_uri(&headers, &uri), None);
    // An HTTP/2 request names the server in its URI and sends no `Host`.
    let absolute = Uri::from_static("https://cell.test/v1/mailbox?after=7");
    assert_eq!(target_uri(&headers, &absolute).as_deref(), expected);
    headers.insert(header::HOST, HeaderValue::from_static("cell.test"));
    assert_eq!(target_uri(&headers, &uri).as_deref(), expected);
    // Two names are no name: which of them was signed would be a guess.
    headers.append(header::HOST, HeaderValue::from_static("other.test"));
    assert_eq!(target_uri(&headers, &uri), None);
}

#[test]
fn signs_what_the_vectors_hold() -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt;

    use crate::auth::tokens::unb64;

    // The seed of the vectors' device key, as a cell key file: 0600, or
    // `load_or_create` refuses it.
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("cell.key");
    std::fs::write(&path, [0x08; 32])?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    let key = CellKey::load_or_create(&path)?;

    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../../contracts/signature.json"))?;
    let cases = vectors["cases"].as_array().ok_or("no cases")?;
    for name in ["get_without_body", "post_with_body"] {
        let case = cases
            .iter()
            .find(|case| case["name"] == name)
            .ok_or("no such case")?;
        let text = |value: &serde_json::Value| value.as_str().map(str::to_owned).ok_or("not text");
        let method: Method = text(&case["method"])?.parse()?;
        let target = text(&case["target_uri"])?;
        let body = unb64(&text(&case["body"])?).ok_or("body")?;
        let expected = &case["headers"];
        // The parameters the case was signed with, read from its own
        // `signature-input`.
        let mut headers = HeaderMap::new();
        for header in ["signature-input", "signature", "content-digest"] {
            if let Some(value) = expected[header].as_str() {
                headers.insert(header, HeaderValue::from_str(value)?);
            }
        }
        let signed = parse(&method, &target, &headers).map_err(|error| format!("{error:?}"))?;
        let body = (!body.is_empty()).then_some(body.as_slice());
        let by = Signer {
            key: &key,
            keyid: &signed.keyid,
            nonce: signed.nonce.as_deref(),
            created: signed.created,
        };
        let made = sign(&by, &method, &target, body, None);
        assert_eq!(
            made.signature_input,
            text(&expected["signature-input"])?,
            "{name}"
        );
        assert_eq!(made.signature, text(&expected["signature"])?, "{name}");
        let digest = expected["content-digest"].as_str().map(str::to_owned);
        assert_eq!(made.content_digest, digest, "{name}");
    }
    Ok(())
}
