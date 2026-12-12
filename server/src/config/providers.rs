//! The settings of the providers a cell calls (docs/guidelines/push.md;
//! docs/guidelines/delivery.md D14; docs/deployment-roadmap.md rules 2 and 4).
//! A push setting names a key file, never holds a key: the files are read
//! and checked when the cell opens (`push::Pusher::open`). The TURN key's
//! secret comes from the environment. None of these types has `Debug`.

use std::net::IpAddr;
use std::path::PathBuf;

use super::{ConfigError, endpoint_ok};

/// What a cell's wakes go through (docs/guidelines/push.md).
#[derive(Clone)]
pub struct PushConfig {
    /// The four `FLARE_APNS_*` settings, all or none.
    pub apns: Option<ApnsConfig>,
    /// `FLARE_FCM_SERVICE_ACCOUNT`.
    pub fcm: Option<FcmConfig>,
    /// `FLARE_APNS_URL`: `https://api.push.apple.com` unless set, with no
    /// trailing `/`.
    pub apns_url: String,
    /// `FLARE_FCM_URL`: `https://fcm.googleapis.com` unless set, with no
    /// trailing `/`.
    pub fcm_url: String,
    /// `FLARE_PUSH_INSECURE_TARGETS=1`: UnifiedPush targets may be `http`
    /// and on loopback or private addresses. Refused unless the cell's host
    /// is loopback or ends in `.test`, and logged when the cell opens.
    pub insecure_targets: bool,
}

/// Apple's push service, authenticated with the app vendor's key.
#[derive(Clone)]
pub struct ApnsConfig {
    /// `FLARE_APNS_KEY`: the `.p8` file, its owner's alone.
    pub key: PathBuf,
    /// `FLARE_APNS_KEY_ID`.
    pub key_id: String,
    /// `FLARE_APNS_TEAM_ID`.
    pub team_id: String,
    /// `FLARE_APNS_TOPIC`: the app's bundle id.
    pub topic: String,
}

/// Firebase Cloud Messaging, authenticated with a service account.
#[derive(Clone)]
pub struct FcmConfig {
    /// `FLARE_FCM_SERVICE_ACCOUNT`: the service account's JSON file, its
    /// owner's alone.
    pub service_account: PathBuf,
}

/// The push settings. A partial APNs set stops the start, and so do
/// insecure targets on a cell named for the internet; no file is read
/// here.
pub(super) fn push(
    get: &impl Fn(&str) -> Option<String>,
    cell_host: &str,
) -> Result<PushConfig, ConfigError> {
    let apns = match (
        get("FLARE_APNS_KEY"),
        get("FLARE_APNS_KEY_ID"),
        get("FLARE_APNS_TEAM_ID"),
        get("FLARE_APNS_TOPIC"),
    ) {
        (None, None, None, None) => None,
        (Some(key), Some(key_id), Some(team_id), Some(topic)) => Some(ApnsConfig {
            key: PathBuf::from(key),
            key_id,
            team_id,
            topic,
        }),
        _ => {
            return Err(ConfigError::Invalid {
                name: "FLARE_APNS_KEY",
                reason: "FLARE_APNS_KEY, FLARE_APNS_KEY_ID, FLARE_APNS_TEAM_ID and FLARE_APNS_TOPIC are set together or not at all",
            });
        }
    };
    let url = |name: &'static str, default: &str| {
        let value = get(name).unwrap_or_else(|| default.to_owned());
        endpoint_ok(name, &value)?;
        Ok::<_, ConfigError>(value.trim_end_matches('/').to_owned())
    };
    let insecure_targets = match get("FLARE_PUSH_INSECURE_TARGETS").as_deref() {
        None | Some("0") => false,
        Some("1") if local(cell_host) => true,
        Some("1") => {
            return Err(ConfigError::Invalid {
                name: "FLARE_PUSH_INSECURE_TARGETS",
                reason: "is for a cell whose FLARE_CELL_HOST is loopback or ends in .test",
            });
        }
        Some(_) => {
            return Err(ConfigError::Invalid {
                name: "FLARE_PUSH_INSECURE_TARGETS",
                reason: "must be 1 or 0",
            });
        }
    };
    Ok(PushConfig {
        apns,
        fcm: get("FLARE_FCM_SERVICE_ACCOUNT").map(|path| FcmConfig {
            service_account: PathBuf::from(path),
        }),
        apns_url: url("FLARE_APNS_URL", "https://api.push.apple.com")?,
        fcm_url: url("FLARE_FCM_URL", "https://fcm.googleapis.com")?,
        insecure_targets,
    })
}

/// Whether `host`, a port perhaps after it, names this machine or a test
/// domain no one can register (RFC 6761).
fn local(host: &str) -> bool {
    let loopback = |name: &str| {
        let bare = name.trim_start_matches('[').trim_end_matches(']');
        name == "localhost" || bare.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
    };
    if loopback(host) {
        return true;
    }
    let name = match host.rsplit_once(':') {
        Some((name, port)) if port.bytes().all(|byte| byte.is_ascii_digit()) => name,
        _ => host,
    };
    loopback(name) || name.ends_with(".test")
}

/// The relay provider calls are given credentials from
/// (docs/guidelines/delivery.md D14). No `Debug`: it holds the TURN key's
/// secret.
#[derive(Clone)]
pub struct TurnConfig {
    /// `FLARE_TURN_KEY_ID`.
    pub key_id: String,
    /// `FLARE_TURN_API_TOKEN`: the TURN key's secret, given once when the
    /// key is made; not a Cloudflare API token.
    pub api_token: String,
    /// `FLARE_TURN_URL`: `https://rtc.live.cloudflare.com` unless set, with
    /// no trailing `/`.
    pub url: String,
}

/// The TURN settings: the key id and its secret together or not at all.
pub(super) fn turn(
    get: &impl Fn(&str) -> Option<String>,
) -> Result<Option<TurnConfig>, ConfigError> {
    let (key_id, api_token) = match (get("FLARE_TURN_KEY_ID"), get("FLARE_TURN_API_TOKEN")) {
        (None, None) => return Ok(None),
        (Some(key_id), Some(api_token)) => (key_id, api_token),
        _ => {
            return Err(ConfigError::Invalid {
                name: "FLARE_TURN_KEY_ID",
                reason: "FLARE_TURN_KEY_ID and FLARE_TURN_API_TOKEN are set together or not at all",
            });
        }
    };
    let url = get("FLARE_TURN_URL").unwrap_or_else(|| "https://rtc.live.cloudflare.com".to_owned());
    endpoint_ok("FLARE_TURN_URL", &url)?;
    Ok(Some(TurnConfig {
        key_id,
        api_token,
        url: url.trim_end_matches('/').to_owned(),
    }))
}
