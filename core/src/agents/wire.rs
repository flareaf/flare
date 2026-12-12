//! Sponsor HTTP for pairing and credentials (ARCHITECTURE.md §6;
//! docs/guidelines/agents.md A3–A6, docs/guidelines/cells.md C1–C3, C7).

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::Method;
use serde::{Deserialize, Deserializer, Serialize, de::Error as _};

use crate::clock::rfc3339;
use crate::codec::{b64url, unb64url};
use crate::credential::{self, Kind};
use crate::link::address_host;
use crate::net::{Body, NetError, Reply};
use crate::session::{Failure, Net};

const PAIRINGS: &str = "/v1/pairings";
const AGENTS: &str = "/v1/agents";
const MAX_EXCHANGE: usize = 4096;
const MAX_DETAILS: usize = 16 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PairingState {
    Waiting,
    Answered,
    Detailed,
    Approved,
    Refused,
    Expired,
}

impl PairingState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Answered => "answered",
            Self::Detailed => "detailed",
            Self::Approved => "approved",
            Self::Refused => "refused",
            Self::Expired => "expired",
        }
    }
}

// The sponsor reads no host claim, agent id or delivery token from this reply.
#[derive(Deserialize)]
pub(crate) struct Pairing {
    #[serde(rename = "pairing_id", deserialize_with = "address")]
    pub id: String,
    code_selector: String,
    #[serde(deserialize_with = "timestamp")]
    pub expires_at: i64,
    pub state: PairingState,
    #[serde(deserialize_with = "exchange")]
    pub hello: Vec<u8>,
    #[serde(default, deserialize_with = "optional_exchange::<_, MAX_EXCHANGE>")]
    pub answer: Option<Vec<u8>>,
    #[serde(default, deserialize_with = "optional_exchange::<_, MAX_DETAILS>")]
    pub details: Option<Vec<u8>>,
    #[serde(default, deserialize_with = "optional_exchange::<_, MAX_EXCHANGE>")]
    pub reply: Option<Vec<u8>>,
}

#[derive(Deserialize)]
pub(crate) struct Agent {
    #[serde(rename = "agent_id", deserialize_with = "address")]
    pub id: String,
    #[serde(deserialize_with = "agent_key")]
    pub agent_key: [u8; 32],
    #[serde(deserialize_with = "timestamp")]
    pub expires_at: i64,
    #[serde(default, deserialize_with = "optional_timestamp")]
    pub last_seen_at: Option<i64>,
    #[serde(default, deserialize_with = "optional_timestamp")]
    pub revoked_at: Option<i64>,
}

/// Only the public envelope goes to the cell. The card stays sealed in `reply`.
#[derive(Serialize)]
pub(crate) struct Credential {
    credential: String,
    expires_at: String,
    key_packages: [String; 0],
}

impl Credential {
    pub(crate) fn new(envelope: &[u8], expires_at: i64) -> Result<Self, Failure> {
        let parsed = credential::read(envelope).map_err(|_| NetError::Unexpected)?;
        let expires = u64::try_from(expires_at).map_err(|_| NetError::Unexpected)?;
        if parsed.kind != Kind::Agent || parsed.not_after != Some(expires) {
            return Err(NetError::Unexpected.into());
        }
        Ok(Self {
            credential: b64url(envelope),
            expires_at: utc_timestamp(expires).ok_or(NetError::Unexpected)?,
            key_packages: [],
        })
    }
}

pub(crate) enum Decision<'a> {
    Approve {
        credential: &'a Credential,
        reply: &'a [u8],
    },
    Refuse,
}

#[derive(Serialize)]
struct DecisionBody<'a> {
    approve: bool,
    reply: Option<String>,
    credential: Option<&'a Credential>,
}

pub(crate) async fn find(net: &Net, selector: &str) -> Result<Pairing, Failure> {
    if selector.len() != 4 || !selector.bytes().all(|b| b.is_ascii_digit()) {
        return Err(NetError::Unexpected.into());
    }
    let path = format!("{PAIRINGS}/codes/{selector}");
    let reply = net.signed(Method::GET, &path, None, &[]).await?;
    let pairing: Pairing = ok_json(&reply)?;
    if pairing.code_selector != selector {
        return Err(NetError::Unexpected.into());
    }
    Ok(pairing)
}

pub(crate) async fn answer(net: &Net, id: &str, answer: &[u8]) -> Result<(), Failure> {
    #[derive(Serialize)]
    struct AnswerBody {
        answer: String,
    }

    let path = addressed(PAIRINGS, id, "/answer")?;
    let body = Body::json(&AnswerBody {
        answer: encode_exchange(answer)?,
    })?;
    let reply = net.signed(Method::PUT, &path, Some(body), &[]).await?;
    Ok(status(&reply, 204)?)
}

/// A retained read is immediate; a long poll holds while `after` still matches.
pub(crate) async fn read(
    net: &Net,
    id: &str,
    after: Option<PairingState>,
) -> Result<Pairing, Failure> {
    let mut path = addressed(PAIRINGS, id, "")?;
    let wait = after.map(|state| {
        path.push_str("?after=");
        path.push_str(state.as_str());
        [("Prefer", "wait=25".to_owned())]
    });
    let headers = wait.as_ref().map_or(&[][..], |headers| &headers[..]);
    // The pairing id is a capability. Like uploads, it is an unsigned
    // request scoped to the active account and its configured transport.
    let reply = net
        .upload_request(Method::GET, &path, None, headers)
        .await?;
    let pairing: Pairing = ok_json(&reply)?;
    if pairing.id != id {
        return Err(NetError::Unexpected.into());
    }
    Ok(pairing)
}

pub(crate) async fn decide(
    net: &Net,
    id: &str,
    decision: Decision<'_>,
) -> Result<Option<Agent>, Failure> {
    let path = addressed(PAIRINGS, id, "/decision")?;
    let body = match decision {
        Decision::Approve { credential, reply } => DecisionBody {
            approve: true,
            reply: Some(encode_exchange(reply)?),
            credential: Some(credential),
        },
        Decision::Refuse => DecisionBody {
            approve: false,
            reply: None,
            credential: None,
        },
    };
    let reply = net
        .signed(Method::PUT, &path, Some(Body::json(&body)?), &[])
        .await?;
    if body.approve {
        let actor: Agent = ok_json(&reply)?;
        if !agent_at_home(net, &actor) {
            return Err(NetError::Unexpected.into());
        }
        Ok(Some(actor))
    } else {
        status(&reply, 204)?;
        Ok(None)
    }
}

pub(crate) async fn list(net: &Net) -> Result<Vec<Agent>, Failure> {
    let reply = net.signed(Method::GET, AGENTS, None, &[]).await?;
    let actors: Vec<Agent> = ok_json(&reply)?;
    if actors.iter().any(|actor| !agent_at_home(net, actor)) {
        return Err(NetError::Unexpected.into());
    }
    Ok(actors)
}

pub(crate) async fn renew(net: &Net, id: &str, credential: &Credential) -> Result<Agent, Failure> {
    let path = addressed(AGENTS, id, "/credential")?;
    let body = Body::json(credential)?;
    let reply = net.signed(Method::PUT, &path, Some(body), &[]).await?;
    let agent: Agent = ok_json(&reply)?;
    if agent.id != id || !agent_at_home(net, &agent) {
        return Err(NetError::Unexpected.into());
    }
    Ok(agent)
}

fn agent_at_home(net: &Net, actor: &Agent) -> bool {
    address_host(&actor.id) == Some(net.client.cell().host.as_str())
}

pub(crate) async fn revoke(net: &Net, id: &str) -> Result<(), Failure> {
    let path = addressed(AGENTS, id, "")?;
    let reply = net.signed(Method::DELETE, &path, None, &[]).await?;
    Ok(status(&reply, 204)?)
}

fn addressed(collection: &str, id: &str, suffix: &str) -> Result<String, NetError> {
    // Validate the entire path segment, never route to the id's host.
    address_host(id).ok_or(NetError::Unexpected)?;
    Ok(format!("{collection}/{id}{suffix}"))
}

fn ok_json<T: for<'de> Deserialize<'de>>(reply: &Reply) -> Result<T, NetError> {
    status(reply, 200)?;
    reply.json()
}

fn status(reply: &Reply, expected: u16) -> Result<(), NetError> {
    if reply.status != expected {
        return Err(NetError::Unexpected);
    }
    Ok(())
}

fn address<'de, D: Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    let id = String::deserialize(de)?;
    address_host(&id).ok_or_else(|| D::Error::custom("invalid address"))?;
    Ok(id)
}

fn agent_key<'de, D: Deserializer<'de>>(de: D) -> Result<[u8; 32], D::Error> {
    let text = String::deserialize(de)?;
    let mut key = [0; 32];
    if text.len() != 43 || !matches!(URL_SAFE_NO_PAD.decode_slice(&text, &mut key), Ok(32)) {
        return Err(D::Error::custom("invalid agent key"));
    }
    Ok(key)
}

fn parse_timestamp(text: &str) -> Option<i64> {
    i64::try_from(rfc3339(text)?).ok()
}

fn timestamp<'de, D: Deserializer<'de>>(de: D) -> Result<i64, D::Error> {
    let text = String::deserialize(de)?;
    parse_timestamp(&text).ok_or_else(|| D::Error::custom("invalid timestamp"))
}

fn optional_timestamp<'de, D: Deserializer<'de>>(de: D) -> Result<Option<i64>, D::Error> {
    Option::<String>::deserialize(de)?
        .map(|text| parse_timestamp(&text).ok_or_else(|| D::Error::custom("invalid timestamp")))
        .transpose()
}

fn exchange<'de, D: Deserializer<'de>>(de: D) -> Result<Vec<u8>, D::Error> {
    let text = String::deserialize(de)?;
    decode_exchange(&text, MAX_EXCHANGE)
}

fn optional_exchange<'de, D: Deserializer<'de>, const MAX: usize>(
    de: D,
) -> Result<Option<Vec<u8>>, D::Error> {
    Option::<String>::deserialize(de)?
        .map(|text| decode_exchange(&text, MAX))
        .transpose()
}

fn decode_exchange<E: serde::de::Error>(text: &str, max: usize) -> Result<Vec<u8>, E> {
    if !text.is_empty()
        && text.len() <= (max * 4).div_ceil(3)
        && let Some(bytes) = unb64url(text)
        && bytes.len() <= max
    {
        return Ok(bytes);
    }
    Err(E::custom("invalid pairing exchange"))
}

fn encode_exchange(bytes: &[u8]) -> Result<String, NetError> {
    if bytes.is_empty() || bytes.len() > MAX_EXCHANGE {
        return Err(NetError::Unexpected);
    }
    Ok(b64url(bytes))
}

/// Inverse of the clock parser's Gregorian day calculation, at UTC.
pub(super) fn utc_timestamp(seconds: u64) -> Option<String> {
    // RFC 3339 uses a four-digit year. This also bounds the arithmetic below.
    if seconds > 253_402_300_799 {
        return None;
    }
    let days = seconds / 86_400 + 719_468;
    let era = days / 146_097;
    let doe = days % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    let hour = seconds / 3600 % 24;
    let minute = seconds / 60 % 60;
    let second = seconds % 60;
    Some(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z"
    ))
}

#[cfg(test)]
mod tests;
