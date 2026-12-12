//! Which cell `--url` names: `GET <url>/v1/cell` once, its host and server
//! kept in `<dir>/cell.json` beside the account so later commands start
//! offline (ARCHITECTURE.md C4, D13; docs/guidelines/cells.md C2). The host
//! is what the device signs requests for (docs/guidelines/keys.md K1); the
//! URL is how it reaches it.

use std::path::Path;

use flare_core::net::{Client, NetError};
use flare_core::{CellAddr, Settings};
use serde::{Deserialize, Serialize};

use crate::out::Out;

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Known {
    url: String,
    host: String,
    server: String,
}

#[derive(Deserialize)]
struct Described {
    host: String,
    server: String,
}

/// Core's settings for `dir` and the cell at `url`.
pub async fn settings(dir: &Path, url: &str) -> Result<Settings, Out> {
    let url = url.trim_end_matches('/');
    let cache = dir.join("cell.json");
    let known = std::fs::read(&cache)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Known>(&bytes).ok())
        .filter(|known| known.url == url);
    let known = match known {
        Some(known) => known,
        None => {
            let known = describe(url).await?;
            if let Ok(bytes) = serde_json::to_vec(&known) {
                let _ = std::fs::write(&cache, bytes);
            }
            known
        }
    };
    Ok(into_settings(dir, known))
}

/// An existing agent may reach only the cell that it was paired on.
pub fn paired_settings(dir: &Path) -> Result<Settings, Out> {
    let cache = dir.join("cell.json");
    let missing = || Out::error("unavailable", "cannot load the paired cell settings");
    if !std::fs::symlink_metadata(&cache).is_ok_and(|metadata| metadata.is_file()) {
        return Err(missing());
    }
    let known = std::fs::read(cache)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or_else(missing)?;
    Ok(into_settings(dir, known))
}

fn into_settings(dir: &Path, known: Known) -> Settings {
    Settings {
        data_dir: dir.to_path_buf(),
        cell: CellAddr {
            host: known.host,
            base: known.url,
        },
        server: known.server,
    }
}

async fn describe(url: &str) -> Result<Known, Out> {
    let Some((_, rest)) = url.split_once("://") else {
        return Err(Out::error("usage", format!("not a URL: {url}")));
    };
    let authority = rest.split('/').next().unwrap_or(rest);
    let client = Client::new(CellAddr {
        host: authority.to_owned(),
        base: url.to_owned(),
    })
    .map_err(|_| unreachable(url))?;
    let described: Described = match client.get("/v1/cell").await.and_then(|reply| reply.json()) {
        Ok(described) => described,
        Err(NetError::Unreachable) => return Err(unreachable(url)),
        Err(_) => {
            return Err(Out::error(
                "not_a_cell",
                format!("{url}/v1/cell did not describe a Flare cell"),
            ));
        }
    };
    Ok(Known {
        url: url.to_owned(),
        host: described.host,
        server: described.server,
    })
}

fn unreachable(url: &str) -> Out {
    Out::error("unreachable", format!("could not reach the cell at {url}"))
}
