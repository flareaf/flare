//! Sponsor pairing wire boundaries (docs/guidelines/agents.md A3, A5).

use ed25519_dalek::SigningKey;
use serde_json::json;

use super::*;

const ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaa@localhost:4181";
const EXPIRY: &str = "2000-02-29T12:34:56Z";
const SECONDS: i64 = 951_827_696;

#[test]
fn retained_pairing_keeps_exact_replay_bytes_without_host_fields() -> Result<(), serde_json::Error>
{
    let sealed = vec![255; MAX_EXCHANGE];
    let details = vec![252; MAX_DETAILS];
    let mut wire = json!({
        "pairing_id": ID,
        "code_selector": "4321",
        "expires_at": EXPIRY,
        "state": "approved",
        "hello": b64url(&[1]),
        "answer": b64url(&[2, 3]),
        "details": b64url(&details),
        "reply": b64url(&sealed),
    });
    let decoded: Pairing = serde_json::from_value(wire.clone())?;
    assert_eq!(decoded.id, ID);
    assert_eq!(decoded.expires_at, SECONDS);
    assert!(decoded.state == PairingState::Approved);
    assert_eq!(decoded.hello, [1]);
    assert_eq!(decoded.answer.as_deref(), Some(&[2, 3][..]));
    assert_eq!(decoded.details.as_deref(), Some(details.as_slice()));
    assert_eq!(decoded.reply.as_deref(), Some(sealed.as_slice()));
    wire["reply"] = json!(b64url(&[0; MAX_EXCHANGE + 1]));
    assert!(serde_json::from_value::<Pairing>(wire).is_err());
    Ok(())
}

#[test]
fn credential_uses_envelope_expiry_and_an_empty_package_list() -> Result<(), Failure> {
    let sponsor = SigningKey::from_bytes(&[1; 32]);
    let subject = SigningKey::from_bytes(&[2; 32]).verifying_key();
    let envelope = credential::build(&sponsor, &subject, Kind::Agent, Some(951_827_696));
    let public = Credential::new(&envelope, SECONDS)?;
    let body = Body::json(&public)?;
    let expected = format!(
        r#"{{"credential":"{}","expires_at":"{EXPIRY}","key_packages":[]}}"#,
        b64url(&envelope)
    );
    assert_eq!(body.bytes, expected.as_bytes());
    assert!(Credential::new(&envelope, SECONDS + 1).is_err());
    Ok(())
}

#[test]
fn malformed_addresses_and_missing_signed_agent_keys_are_rejected() {
    for invalid in [
        "aaaaaaaaaaaaaaaaaaaaaaaaaa@cell.example/extra",
        "aaaaaaaaaaaaaaaaaaaaaaaaaa@cell.example?wait=25",
        "aaaaaaaaaaaaaaaaaaaaaaaaaa@cell.example%2fextra",
        "aaaaaaaaaaaaaaaaaaaaaaaaab@cell.example",
    ] {
        assert!(addressed(PAIRINGS, invalid, "").is_err());
    }
    let mut wire = json!({"agent_id": ID, "expires_at": EXPIRY});
    assert!(serde_json::from_value::<Agent>(wire.clone()).is_err());
    wire["agent_key"] = json!(b64url(&[1; 31]));
    assert!(serde_json::from_value::<Agent>(wire).is_err());
}
