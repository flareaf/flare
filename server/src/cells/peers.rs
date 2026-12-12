//! Peers of this cell and the one client that calls them (docs/guidelines/cells.md C1, C5).
//!
//! `FLARE_PEERS` names a JSON array of the server's cells, each
//! `{"host", "public_key", "number", "url", "directory"}`: the host it
//! answers to (its `FLARE_CELL_HOST`), its key in base64url, its number
//! from 0 to 9, where to connect to it (`https://<host>` unless given;
//! `http` only to this machine, for tests), and `"directory": true` on
//! exactly one entry. Every cell ships the same file: it must hold this
//! cell's own entry, with this cell's key and number, which is not a peer;
//! no key may appear twice; and a `FLARE_DIRECTORY` that is set must name
//! the entry the file marks. The file is the only source of peer keys
//! (decision 32). `PeerClient` is the only code that sends a request to
//! another cell, signed for that cell's host over a nonce it gave (K1).

mod client;

use std::collections::HashSet;
use std::time::Duration;

use reqwest::Url;
use serde::Deserialize;

pub use self::client::{PeerClient, read_capped};
use crate::auth::tokens::unb64;
use crate::config::{self, Config, ConfigError};
use crate::error::ApiError;
use crate::refusal;

/// How long one `send` may take, its nonces and its retry included: more
/// than the 25 seconds a held request waits on the peer, less than this
/// cell's own 30-second deadline, so a peer that does not answer is this
/// cell's 503, not a 408 that blames the caller.
pub const PEER_WITHIN: Duration = Duration::from_secs(28);
/// What a peer's answer this cell reads whole may hold: a nonce batch, a
/// refusal, a lookup, a pairing's answer.
pub const ANSWER_CAP: usize = 64 * 1024;

pub(super) const UNREACHABLE: ApiError = ApiError::Unavailable(refusal::PEER_UNREACHABLE);

/// Another cell of this server, as the peers file lists it.
pub struct PeerEntry {
    /// Its `FLARE_CELL_HOST`: what every request to it is signed for.
    pub host: String,
    pub public_key: [u8; 32],
    pub number: u8,
    /// Where to connect to it, and nothing more.
    pub url: Url,
}

/// The peers of this cell, sorted by host, and the cell the file marks as
/// the directory. Empty, with no directory, on a server of one cell.
#[derive(Default)]
pub struct Peers {
    peers: Vec<PeerEntry>,
    directory: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileEntry {
    host: String,
    public_key: String,
    number: u64,
    url: Option<String>,
    #[serde(default)]
    directory: bool,
}

fn invalid(reason: &'static str) -> ConfigError {
    ConfigError::Invalid {
        name: "FLARE_PEERS",
        reason,
    }
}

/// Where to connect to `host`: `https`, or `http` to this machine alone.
fn url_of(host: &str, url: Option<String>) -> Result<Url, ConfigError> {
    let url = url.unwrap_or_else(|| format!("https://{host}"));
    let url = Url::parse(&url).ok().filter(|url| match url.scheme() {
        "https" => url.has_host(),
        "http" => matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost")),
        _ => false,
    });
    url.ok_or(invalid(
        "holds a url that is not https, or http to another machine",
    ))
}

impl Peers {
    /// Reads `FLARE_PEERS`; none when it is unset. Anything the file holds
    /// that the rules above refuse stops the program.
    pub fn load(config: &Config, own_key: &[u8; 32]) -> Result<Peers, ConfigError> {
        let Some(path) = &config.peers else {
            return Ok(Peers::default());
        };
        let bytes = std::fs::read(path).map_err(|_| invalid("cannot be read"))?;
        let entries: Vec<FileEntry> = serde_json::from_slice(&bytes).map_err(|_| {
            invalid("must be a JSON array of cells, each with host, public_key, number and url")
        })?;
        let mut hosts = HashSet::new();
        let mut keys = HashSet::new();
        let mut numbers = HashSet::from([config.cell_number]);
        let (mut own, mut directory) = (false, None);
        let mut peers = Vec::with_capacity(entries.len());
        for entry in entries {
            let host = config::host("FLARE_PEERS", &entry.host)?;
            let public_key: [u8; 32] = unb64(&entry.public_key)
                .and_then(|key| key.try_into().ok())
                .ok_or(invalid(
                    "holds a public key that is not 32 bytes of base64url",
                ))?;
            let number = u8::try_from(entry.number)
                .ok()
                .filter(|number| *number <= 9)
                .ok_or(invalid("holds a number above 9"))?;
            if !hosts.insert(host.clone()) {
                return Err(invalid("lists a host twice"));
            }
            if entry.directory && directory.replace(host.clone()).is_some() {
                return Err(invalid("marks two cells as the directory"));
            }
            let is_own = host == config.cell_host;
            if !is_own && &public_key == own_key {
                return Err(invalid("lists this cell's key under another host"));
            }
            if !keys.insert(public_key) {
                return Err(invalid("lists one public key twice"));
            }
            if is_own {
                if &public_key != own_key || number != config.cell_number {
                    return Err(invalid(
                        "lists this cell with another key or another FLARE_CELL_NUMBER",
                    ));
                }
                own = true;
                continue;
            }
            if !numbers.insert(number) {
                return Err(invalid("gives two cells the same number"));
            }
            let url = url_of(&host, entry.url)?;
            peers.push(PeerEntry {
                host,
                public_key,
                number,
                url,
            });
        }
        if !own {
            return Err(invalid("does not list this cell"));
        }
        let directory = directory.ok_or(invalid("marks no cell as the directory"))?;
        if config.directory_named && config.directory != directory {
            return Err(ConfigError::Invalid {
                name: "FLARE_DIRECTORY",
                reason: "names another cell than the one FLARE_PEERS marks as the directory",
            });
        }
        peers.sort_by(|a, b| a.host.cmp(&b.host));
        Ok(Peers {
            peers,
            directory: Some(directory),
        })
    }

    /// The cell the peers file marks as the directory; none without a file.
    pub fn directory(&self) -> Option<&str> {
        self.directory.as_deref()
    }

    /// The peer that answers to `host`, compared without regard to case.
    pub fn get(&self, host: &str) -> Option<&PeerEntry> {
        self.peers
            .iter()
            .find(|peer| peer.host.eq_ignore_ascii_case(host))
    }

    /// The peer with this number.
    pub fn by_number(&self, number: u8) -> Option<&PeerEntry> {
        self.peers.iter().find(|peer| peer.number == number)
    }

    /// The peers' hosts, sorted.
    pub fn hosts(&self) -> impl Iterator<Item = &str> {
        self.peers.iter().map(|peer| peer.host.as_str())
    }

    /// Every peer, sorted by host.
    pub fn iter(&self) -> impl Iterator<Item = &PeerEntry> {
        self.peers.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.peers.is_empty()
    }
}
