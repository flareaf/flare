//! TURN credentials minted from the relay provider
//! (docs/guidelines/delivery.md D14; ARCHITECTURE.md §7). One HTTPS call
//! per mint, sent nothing that names a device; nothing is kept but whether
//! the last mint failed, for the monitor's `turn`
//! (docs/guidelines/observability.md O5). Only `stun:`, `turn:` and
//! `turns:` URLs reach a client: a provider's other URL could send callers
//! to a host of its choosing. Lines carry fixed messages and a `status`,
//! never the error, whose text can hold the URL.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::Deserialize;

use crate::api::delivery::devices::TurnCredentials;
use crate::config::TurnConfig;
use crate::error::{ApiError, ApiResult};
use crate::refusal;

/// Seconds minted credentials last: an hour. A longer call mints again.
pub const TURN_TTL_SECONDS: u32 = 3600;

/// The schemes of the URLs passed on to a client.
const SCHEMES: [&str; 3] = ["stun:", "turn:", "turns:"];

/// How long the provider has to answer.
const TIMEOUT: Duration = Duration::from_secs(10);

/// The cell's minter of relay credentials.
pub struct Turn {
    client: reqwest::Client,
    config: Option<TurnConfig>,
    failing: AtomicBool,
}

/// The provider's answer to `generate-ice-servers`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IceServers {
    ice_servers: Vec<IceServer>,
}

#[derive(Deserialize)]
struct IceServer {
    urls: Vec<String>,
    username: Option<String>,
    credential: Option<String>,
}

impl IceServers {
    /// The first entry with a username and a credential, if every URL of
    /// it is one `SCHEMES` names.
    fn usable(self) -> Option<TurnCredentials> {
        let found = self.ice_servers.into_iter().find_map(|server| {
            Some(TurnCredentials {
                urls: server.urls,
                username: server.username?,
                credential: server.credential?,
                ttl: TURN_TTL_SECONDS,
            })
        });
        let Some(found) = found else {
            tracing::warn!("turn provider gave no credentials");
            return None;
        };
        let known = |url: &String| SCHEMES.iter().any(|scheme| url.starts_with(scheme));
        if found.urls.is_empty() || !found.urls.iter().all(known) {
            tracing::warn!("turn provider gave a url that is not stun or turn");
            return None;
        }
        Some(found)
    }
}

impl Turn {
    pub fn new(client: reqwest::Client, config: Option<TurnConfig>) -> Turn {
        Turn {
            client,
            config,
            failing: AtomicBool::new(false),
        }
    }

    /// Whether the last mint found the provider failing: the monitor's
    /// `turn` (docs/guidelines/observability.md O5).
    pub fn failing(&self) -> bool {
        self.failing.load(Ordering::Relaxed)
    }

    /// One set of credentials, fresh from the provider: never shared
    /// between callers, since the provider meters each and a shared one
    /// would link them.
    pub async fn mint(&self) -> ApiResult<TurnCredentials> {
        let Some(cfg) = &self.config else {
            return Err(ApiError::Unavailable(refusal::CALLS_NOT_SET_UP));
        };
        let url = format!(
            "{}/v1/turn/keys/{}/credentials/generate-ice-servers",
            cfg.url, cfg.key_id
        );
        let answer = self
            .client
            .post(url)
            .bearer_auth(&cfg.api_token)
            .timeout(TIMEOUT)
            .json(&serde_json::json!({ "ttl": TURN_TTL_SECONDS }))
            .send()
            .await;
        let servers = match answer {
            Ok(r) if r.status().is_success() => r
                .json::<IceServers>()
                .await
                .inspect_err(|_| tracing::warn!("turn provider answer unreadable"))
                .ok(),
            Ok(r) => {
                tracing::warn!(status = r.status().as_u16(), "turn provider refused");
                None
            }
            Err(_) => {
                tracing::warn!("turn provider unreachable");
                None
            }
        };
        let minted = servers.and_then(IceServers::usable);
        self.failing.store(minted.is_none(), Ordering::Relaxed);
        minted.ok_or(ApiError::Unavailable(refusal::RELAY_PROVIDER_UNAVAILABLE))
    }
}
