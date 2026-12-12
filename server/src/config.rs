//! Settings (docs/threesix-lineage.md "Kept as is"; ARCHITECTURE.md D9, D13,
//! §9): every `FLARE_*` variable is read here, once, at start. A bad value
//! stops the program; its error names the variable and the reason, never the
//! value.

use std::net::SocketAddr;
use std::path::PathBuf;

use crate::address;
use crate::store::outbox::OUTBOX_MAX_BYTES;

/// What the program was started with. It has no `Debug`: it holds the S3
/// secret.
pub struct Config {
    /// `FLARE_LISTEN`: where the HTTP listener binds.
    pub listen: SocketAddr,
    /// `FLARE_CELL_HOST`: this cell, the part after `@` in every address it
    /// is home to (D13), and the host a request signature must name (K1).
    pub cell_host: String,
    /// `FLARE_SERVER`: the server the cell belongs to. The cell host unless
    /// set.
    pub server: String,
    /// `FLARE_DB`: the SQLite database file.
    pub db: PathBuf,
    /// `FLARE_CELL_KEY`: the file that holds the cell's signing key.
    pub cell_key: PathBuf,
    /// `FLARE_VRF_KEY`: the directory's VRF key. Beside the cell key unless
    /// set.
    pub vrf_key: PathBuf,
    /// `FLARE_BLOBS`: where blobs are kept.
    pub blobs: BlobLocation,
    /// `FLARE_S3_ENDPOINT`. The three S3 settings are required with `s3://`.
    pub s3_endpoint: Option<String>,
    /// `FLARE_S3_ACCESS_KEY`.
    pub s3_access_key: Option<String>,
    /// `FLARE_S3_SECRET_KEY`.
    pub s3_secret_key: Option<String>,
    /// `FLARE_UPLOAD_DIR`: where unfinished uploads are kept.
    pub upload_dir: PathBuf,
    /// `FLARE_PEERS`: the file that lists the server's cells
    /// (`cells::peers`).
    pub peers: Option<PathBuf>,
    /// `FLARE_CELL_NUMBER`: this cell's number on its server, 0 to 9, the
    /// first digit of every short code it gives (ARCHITECTURE.md §9). 0
    /// unless set.
    pub cell_number: u8,
    /// `FLARE_DIRECTORY`: the cell that writes the server's handles, key log
    /// and homes. With `FLARE_PEERS`, the cell its file marks as the
    /// directory (`cells::peers`); else the cell host unless set.
    pub directory: String,
    /// Whether `FLARE_DIRECTORY` was set: then the peers file must agree.
    pub directory_named: bool,
    /// `FLARE_MAX_MESSAGE_BYTES`: the largest ciphertext a send may carry.
    pub max_message_bytes: usize,
    /// `FLARE_MAX_HANDSHAKE_BYTES`: the largest commit, and the largest
    /// Welcome, a commit may carry. At least `max_message_bytes`.
    pub max_handshake_bytes: usize,
    /// `FLARE_MAX_BLOB_BYTES`: the largest blob. At most the burst of a
    /// group's upload bytes (1 GiB), or a start of it could never be taken.
    pub max_blob_bytes: u64,
    /// `FLARE_BLOB_MIN_FREE_BYTES`: the free space an upload must leave on
    /// the upload directory and the blob directory; 2 GiB unless set
    /// (docs/guidelines/delivery.md D12).
    pub blob_min_free_bytes: u64,
    /// `FLARE_BLOB_RETENTION`: `relay` (the default) holds a blob until its
    /// group has read it, 30 days at most; `keep` holds it 30 days
    /// (docs/guidelines/delivery.md D13).
    pub blob_retention: BlobRetention,
    /// `FLARE_GROUP_BLOB_BYTES`: what one group's blobs not yet ended may
    /// hold by their declared sizes; 4 GiB unless set, never under
    /// `FLARE_MAX_BLOB_BYTES` (docs/guidelines/delivery.md D13).
    pub group_blob_bytes: u64,
    /// `FLARE_MEDIA`: whether this cell offers media (photos, video, files,
    /// voice notes), told to clients in `GET /v1/cell`.
    /// Off unless the operator turns it on (roadmap decision 30). Blobs are
    /// served either way: a group's tree is a blob too.
    pub media: bool,
    /// `FLARE_AGENTS`: whether this cell offers agents, told to clients in
    /// `GET /v1/cell` (docs/guidelines/release.md R7). Off unless the
    /// operator turns it on. Off, it refuses pairings, renewals and every
    /// agent's token and signature; a person still lists and revokes their
    /// agents.
    pub agents: bool,
    /// `FLARE_LINK_PREVIEWS`: whether this cell lets a private build offer
    /// link previews, told to clients in `GET /v1/cell`. Off unless the
    /// operator turns it on. Policy only: the server fetches no URL, and
    /// the switch confers neither media nor anyone's consent.
    pub link_previews: bool,
    /// `FLARE_S3_REGION`: the region requests to the S3 service are signed
    /// for. `auto` unless set, which is R2's.
    pub s3_region: String,
    /// `FLARE_MAILBOX_TTL_DAYS`: how long an unread mailbox item is kept.
    pub mailbox_ttl_days: u32,
    /// `FLARE_OUTBOX_MAX_BYTES`: what the outbox holds for one peer before
    /// its oldest messages go; 1 GiB unless set (docs/guidelines/cells.md
    /// C10).
    pub outbox_max_bytes: u64,
    /// `FLARE_METRICS_DIR`: one private directory for this cell's closed
    /// delivery snapshots. Unset means no collection.
    pub metrics_dir: Option<PathBuf>,
    /// `FLARE_METRICS_TIER`: local-only provenance for those snapshots.
    pub metrics_tier: MetricsTier,
    /// The push providers (docs/guidelines/push.md): `FLARE_APNS_*`,
    /// `FLARE_FCM_*` and `FLARE_PUSH_INSECURE_TARGETS`.
    pub push: PushConfig,
    /// The relay provider for calls (docs/guidelines/delivery.md D14):
    /// `FLARE_TURN_*`, or `None` when calls are not set up. Calls are
    /// offered (`GET /v1/cell` `calls`) exactly when this is set.
    pub turn: Option<TurnConfig>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MetricsTier {
    Local,
    Staging,
    Production,
}

/// Where blobs are kept: a directory, or a bucket on an S3 service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlobLocation {
    File(PathBuf),
    S3 { bucket: String },
}

/// What one group's blobs may hold unless `FLARE_GROUP_BLOB_BYTES` says
/// otherwise: 4 GiB.
pub const GROUP_BLOB_BYTES: u64 = 4 << 30;

/// How long a finished blob is held (docs/guidelines/delivery.md D13).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlobRetention {
    /// Until every device of its group has read it, 30 days at most.
    Relay,
    /// 30 days.
    Keep,
}

impl Config {
    /// The settings of this process.
    pub fn from_env() -> Result<Config, ConfigError> {
        Config::from_lookup(|name| std::env::var(name).ok())
    }

    /// The settings `lookup` answers. An empty value counts as unset. Tests
    /// use it so they never touch the process environment.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Config, ConfigError> {
        let get = |name: &str| lookup(name).filter(|value| !value.is_empty());
        let path = |name: &str, default: &str| {
            get(name).map_or_else(|| PathBuf::from(default), PathBuf::from)
        };

        let listen = match get("FLARE_LISTEN") {
            Some(value) => value.parse().map_err(|_| ConfigError::Invalid {
                name: "FLARE_LISTEN",
                reason: "must be an address and a port, like 127.0.0.1:8080",
            })?,
            None => SocketAddr::from(([127, 0, 0, 1], 8080)),
        };
        let cell_host = match get("FLARE_CELL_HOST") {
            Some(value) => host("FLARE_CELL_HOST", &value)?,
            None => "localhost".to_owned(),
        };
        let host_or_cell = |name: &'static str| match get(name) {
            Some(value) => host(name, &value),
            None => Ok(cell_host.clone()),
        };
        let server = host_or_cell("FLARE_SERVER")?;
        let directory = host_or_cell("FLARE_DIRECTORY")?;
        let cell_number = match get("FLARE_CELL_NUMBER") {
            None => 0,
            Some(value) => value
                .parse::<u8>()
                .ok()
                .filter(|number| *number <= 9)
                .ok_or(ConfigError::Invalid {
                    name: "FLARE_CELL_NUMBER",
                    reason: "must be a whole number from 0 to 9",
                })?,
        };
        let blobs = match get("FLARE_BLOBS") {
            Some(value) => blob_location(&value)?,
            None => BlobLocation::File(PathBuf::from("flare-blobs")),
        };
        let s3 = |name: &'static str| match (get(name), &blobs) {
            (None, BlobLocation::S3 { .. }) => Err(ConfigError::Invalid {
                name,
                reason: "is required when FLARE_BLOBS is s3://",
            }),
            (value, _) => Ok(value),
        };
        let metrics_tier = match get("FLARE_METRICS_TIER").as_deref() {
            None | Some("local") => MetricsTier::Local,
            Some("staging") => MetricsTier::Staging,
            Some("production") => MetricsTier::Production,
            Some(_) => {
                return Err(ConfigError::Invalid {
                    name: "FLARE_METRICS_TIER",
                    reason: "must be local, staging or production",
                });
            }
        };
        let blob_retention = match get("FLARE_BLOB_RETENTION").as_deref() {
            None | Some("relay") => BlobRetention::Relay,
            Some("keep") => BlobRetention::Keep,
            Some(_) => {
                return Err(ConfigError::Invalid {
                    name: "FLARE_BLOB_RETENTION",
                    reason: "must be relay or keep",
                });
            }
        };
        let max_message_bytes = number(&get, "FLARE_MAX_MESSAGE_BYTES", 262_144)?;
        let max_handshake_bytes = number(&get, "FLARE_MAX_HANDSHAKE_BYTES", 1_048_576)?;
        if max_handshake_bytes < max_message_bytes {
            return Err(ConfigError::Invalid {
                name: "FLARE_MAX_HANDSHAKE_BYTES",
                reason: "must be at least FLARE_MAX_MESSAGE_BYTES",
            });
        }
        let max_blob_bytes = number(&get, "FLARE_MAX_BLOB_BYTES", 104_857_600)?;
        let burst = crate::ratelimit::burst(crate::ratelimit::Class::BlobBytes);
        if crate::ratelimit::mib(max_blob_bytes) > burst {
            return Err(ConfigError::Invalid {
                name: "FLARE_MAX_BLOB_BYTES",
                reason: "must be at most 1 GiB, what a group may start uploading at once",
            });
        }
        let group_blob_bytes = number(&get, "FLARE_GROUP_BLOB_BYTES", GROUP_BLOB_BYTES)?;
        if group_blob_bytes < max_blob_bytes {
            return Err(ConfigError::Invalid {
                name: "FLARE_GROUP_BLOB_BYTES",
                reason: "must be at least FLARE_MAX_BLOB_BYTES",
            });
        }
        let s3_endpoint = s3("FLARE_S3_ENDPOINT")?;
        if let Some(endpoint) = &s3_endpoint {
            endpoint_ok("FLARE_S3_ENDPOINT", endpoint)?;
        }
        let cell_key = path("FLARE_CELL_KEY", "flare-cell.key");
        let vrf_key = get("FLARE_VRF_KEY")
            .map_or_else(|| cell_key.with_file_name("flare-vrf.key"), PathBuf::from);

        Ok(Config {
            listen,
            server,
            directory,
            directory_named: get("FLARE_DIRECTORY").is_some(),
            db: path("FLARE_DB", "flare.db"),
            cell_key,
            vrf_key,
            s3_endpoint,
            s3_access_key: s3("FLARE_S3_ACCESS_KEY")?,
            s3_secret_key: s3("FLARE_S3_SECRET_KEY")?,
            upload_dir: path("FLARE_UPLOAD_DIR", "flare-uploads"),
            peers: get("FLARE_PEERS").map(PathBuf::from),
            cell_number,
            max_message_bytes,
            max_handshake_bytes,
            max_blob_bytes,
            blob_min_free_bytes: number(&get, "FLARE_BLOB_MIN_FREE_BYTES", 2 << 30)?,
            blob_retention,
            group_blob_bytes,
            media: switch(&get, "FLARE_MEDIA")?,
            agents: switch(&get, "FLARE_AGENTS")?,
            link_previews: switch(&get, "FLARE_LINK_PREVIEWS")?,
            s3_region: get("FLARE_S3_REGION").unwrap_or_else(|| "auto".to_owned()),
            mailbox_ttl_days: number(&get, "FLARE_MAILBOX_TTL_DAYS", 30)?,
            outbox_max_bytes: number(&get, "FLARE_OUTBOX_MAX_BYTES", OUTBOX_MAX_BYTES)?,
            metrics_dir: get("FLARE_METRICS_DIR").map(PathBuf::from),
            metrics_tier,
            push: providers::push(&get, &cell_host)?,
            turn: providers::turn(&get)?,
            cell_host,
            blobs,
        })
    }
}

/// A cell's or a server's name, lowercased.
pub(crate) fn host(name: &'static str, value: &str) -> Result<String, ConfigError> {
    let value = value.to_lowercase();
    // It is the host of every address the cell makes, so the address rule
    // decides (docs/guidelines/cells.md C1).
    if !address::is_host(&value) {
        return Err(ConfigError::Invalid {
            name,
            reason: "must be a host name: letters, digits, '.', '-' and ':'",
        });
    }
    Ok(value)
}

/// An endpoint the cell calls is reached over https, or over http to this
/// machine: the bytes, the signed URLs and the bearers cross the network
/// in the clear otherwise. `FLARE_S3_ENDPOINT`, the push URLs and
/// `FLARE_TURN_URL`.
pub(super) fn endpoint_ok(name: &'static str, value: &str) -> Result<(), ConfigError> {
    let url = reqwest::Url::parse(value).map_err(|_| ConfigError::Invalid {
        name,
        reason: "must be a URL",
    })?;
    let host = url.host_str().unwrap_or_default();
    let address = host.trim_start_matches('[').trim_end_matches(']');
    let loopback = host == "localhost"
        || address
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback());
    match url.scheme() {
        "https" => Ok(()),
        "http" if loopback => Ok(()),
        _ => Err(ConfigError::Invalid {
            name,
            reason: "must be https, or http to a loopback address",
        }),
    }
}

fn blob_location(value: &str) -> Result<BlobLocation, ConfigError> {
    if let Some(path) = value.strip_prefix("file://")
        && path.starts_with('/')
    {
        return Ok(BlobLocation::File(PathBuf::from(path)));
    }
    if let Some(bucket) = value.strip_prefix("s3://")
        && !bucket.is_empty()
    {
        return Ok(BlobLocation::S3 {
            bucket: bucket.to_owned(),
        });
    }
    Err(ConfigError::Invalid {
        name: "FLARE_BLOBS",
        reason: "must be file:// and an absolute path, or s3:// and a bucket",
    })
}

mod error;
mod providers;
mod values;

pub use self::error::ConfigError;
pub use self::providers::{ApnsConfig, FcmConfig, PushConfig, TurnConfig};
use self::values::{number, switch};

#[cfg(test)]
mod tests;
