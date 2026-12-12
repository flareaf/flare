//! Unsigned link-window open and poll, and the signed one-shot offer
//! (docs/guidelines/keys.md K8). Requests use the caller's configured cell;
//! an addressed window goes in the path, never in the URL authority.

use reqwest::Method;
use serde::{Deserialize, Serialize};

use crate::clock::rfc3339;
use crate::codec::{b64url, unb64url};
use crate::net::{Body, Client, NetError, Reply};
use crate::session::{Failure, Net};

use super::code::WindowId;
use super::offer::MAX_SEALED;

const WINDOWS: &str = "/v1/link-windows";
const MAX_ENCODED: usize = (MAX_SEALED * 4).div_ceil(3);
/// The home cell retains an unconfirmed window for ten minutes (K8).
pub(super) const LIFETIME_SECS: u64 = 600;

pub(crate) struct Window {
    pub window_id: WindowId,
    /// Unix seconds, parsed from the cell's RFC 3339 timestamp.
    pub expires_at: u64,
    pub state: State,
}

pub(crate) enum State {
    Waiting,
    Offered(Vec<u8>),
    Expired,
}

#[derive(Deserialize)]
struct WireWindow {
    window_id: String,
    expires_at: String,
    state: WireState,
    sealed: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum WireState {
    Waiting,
    Offered,
    Expired,
}

#[derive(Serialize)]
struct WireOffer {
    sealed: String,
}

pub(crate) async fn open(client: &Client) -> Result<Window, NetError> {
    let reply = client.unsigned(Method::POST, WINDOWS, None, &[]).await?;
    let window = decode(&reply, 201)?;
    if window.window_id.host() != client.cell().host || !matches!(window.state, State::Waiting) {
        return Err(NetError::Unexpected);
    }
    Ok(window)
}

pub(crate) async fn get(client: &Client, id: &WindowId, wait: bool) -> Result<Window, NetError> {
    let headers = wait.then(|| [("Prefer", "wait=25".to_owned())]);
    let headers = headers.as_ref().map_or(&[][..], |headers| &headers[..]);
    let reply = client
        .unsigned(Method::GET, &path(id), None, headers)
        .await?;
    let window = decode(&reply, 200)?;
    if &window.window_id != id {
        return Err(NetError::Unexpected);
    }
    Ok(window)
}

pub(crate) async fn offer(net: &Net, id: &WindowId, sealed: &[u8]) -> Result<(), Failure> {
    if sealed.is_empty() || sealed.len() > MAX_SEALED {
        return Err(NetError::Unexpected.into());
    }
    let body = Body::json(&WireOffer {
        sealed: b64url(sealed),
    })?;
    let path = format!("{}/offer", path(id));
    let reply = net.signed(Method::PUT, &path, Some(body), &[]).await?;
    if reply.status != 204 {
        return Err(NetError::Unexpected.into());
    }
    Ok(())
}

fn path(id: &WindowId) -> String {
    // Canonical WindowId contains only path-segment characters; '%' and
    // delimiters that could introduce a second segment or query cannot occur.
    format!("{WINDOWS}/{}", id.as_str())
}

fn decode(reply: &Reply, status: u16) -> Result<Window, NetError> {
    if reply.status != status {
        return Err(NetError::Unexpected);
    }
    let wire: WireWindow = reply.json()?;
    let window_id = WindowId::parse(&wire.window_id).ok_or(NetError::Unexpected)?;
    let expires_at = rfc3339(&wire.expires_at).ok_or(NetError::Unexpected)?;
    let state = match (wire.state, wire.sealed) {
        (WireState::Waiting, None) => State::Waiting,
        (WireState::Expired, None) => State::Expired,
        (WireState::Offered, Some(text)) if !text.is_empty() && text.len() <= MAX_ENCODED => {
            State::Offered(unb64url(&text).ok_or(NetError::Unexpected)?)
        }
        _ => return Err(NetError::Unexpected),
    };
    Ok(Window {
        window_id,
        expires_at,
        state,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_state_requires_matching_ciphertext_and_valid_time() -> Result<(), NetError> {
        fn reply(state: &str, until: &str, sealed: Option<&str>) -> Reply {
            Reply {
                status: 200,
                headers: Default::default(),
                body: serde_json::json!({
                    "window_id": "aaaaaaaaaaaaaaaaaaaaaaaaae@localhost:4181",
                    "expires_at": until,
                    "state": state,
                    "sealed": sealed,
                })
                .to_string()
                .into_bytes(),
            }
        }
        let time = "1970-01-01T00:10:00Z";
        let window = decode(&reply("offered", time, Some("AQI")), 200)?;
        assert_eq!(window.expires_at, 600);
        assert!(matches!(window.state, State::Offered(bytes) if bytes == [1, 2]));
        assert!(decode(&reply("waiting", time, Some("AQI")), 200).is_err());
        assert!(decode(&reply("offered", time, None), 200).is_err());
        assert!(decode(&reply("expired", "not a time", None), 200).is_err());
        Ok(())
    }
}
