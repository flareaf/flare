//! Choose an account's server before keys exist (wireframe 1.1;
//! docs/guidelines/app.md F2–F4, F7; ARCHITECTURE.md D9, D14).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::MutexGuard;

use crate::engine::{Core, Settings};
use crate::link::{Roster, valid_host};
use crate::net::{CellAddr, Client, NetError};
use crate::outcome::{SignupServer, UseServer};
use crate::session::Session;

#[cfg(test)]
mod tests;

const FILE: &str = "server.json";
const MAX_CHOICE_BYTES: u64 = 1024;
const MAX_AUTHORITY_BYTES: usize = 253 + 1 + 5;
const PROBE_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_ROSTER_BYTES: usize = 64 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Choice {
    cell: String,
    server: String,
}

impl Choice {
    pub(crate) fn load(settings: &Settings) -> Option<Self> {
        let path = settings.data_dir.join(FILE);
        if !path.symlink_metadata().ok()?.is_file() {
            return None;
        }
        let mut bytes = Vec::new();
        File::open(path)
            .ok()?
            .take(MAX_CHOICE_BYTES + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() as u64 > MAX_CHOICE_BYTES {
            return None;
        }
        let choice: Self = serde_json::from_slice(&bytes).ok()?;
        choice.valid(settings).then_some(choice)
    }

    fn valid(&self, settings: &Settings) -> bool {
        // Never turn an explicitly chosen HTTPS cell into a build's local
        // development override when create or reload resolves the host.
        choice_host(&self.cell)
            && choice_host(&self.server)
            && (self.cell != settings.cell.host
                || settings.cell.base.strip_prefix("https://") == Some(self.cell.as_str()))
    }
}

impl Core {
    /// The server selected for a new account; existing accounts use their own home.
    pub async fn signup_server(&self) -> SignupServer {
        let _session = self.inner.session.lock().await;
        self.with_signup_choice(|choice| SignupServer::Ok {
            server: choice
                .map_or(&self.inner.settings.server, |choice| &choice.server)
                .clone(),
            default_server: self.inner.settings.server.clone(),
            chosen: choice.is_some(),
        })
    }

    /// Probe `https://<name>/v1/cell` and keep the cell it names, not the
    /// front door. An explicit reset or the build's name restores the default.
    pub async fn use_server(&self, raw: &str) -> UseServer {
        if raw.is_empty() {
            return self.choose_server(None).await;
        }
        let raw = raw.trim();
        let name = raw.strip_prefix("https://").unwrap_or(raw);
        let name = name.strip_suffix('/').unwrap_or(name);
        if name.len() > MAX_AUTHORITY_BYTES {
            return UseServer::InvalidName;
        }
        let name = name.to_ascii_lowercase();
        if name == self.inner.settings.server {
            return self.choose_server(None).await;
        }
        if !server_name(&name) {
            return UseServer::InvalidName;
        }
        self.choose_server(Some(CellAddr::https(&name))).await
    }

    async fn choose_server(&self, probe_at: Option<CellAddr>) -> UseServer {
        // This is the same lock that key creation, linking and erase use.
        // Keep it through the probe and the synchronous disk+memory commit.
        let session = self.inner.session.lock().await;
        if self.load_wipe_marker().is_some() {
            return UseServer::Failed;
        }
        if session.is_some() {
            return UseServer::AccountExists;
        }
        match self.enrollment_keys_present().await {
            Ok(true) => return UseServer::AccountExists,
            Ok(false) => {}
            Err(_) => return UseServer::Failed,
        }
        let choice = if let Some(at) = probe_at {
            let choice = match probe(at).await {
                Ok(choice) => choice,
                Err(NetError::Unreachable) => return UseServer::Unreachable,
                Err(_) => return UseServer::NotAServer,
            };
            if !choice.valid(&self.inner.settings) {
                return UseServer::NotAServer;
            }
            Some(choice)
        } else {
            None
        };
        if self.persist_signup_choice(&session, choice).is_err() {
            return UseServer::Failed;
        }
        let cell = self.signup_cell();
        let server = self.signup_name_for(&cell.host);
        self.bind_cell(&cell, Some(&server));
        UseServer::Chosen {
            server,
            cell: cell.host,
        }
    }

    pub(crate) fn signup_cell(&self) -> CellAddr {
        self.with_signup_choice(|choice| match choice {
            Some(choice) => self.cell_for(&choice.cell),
            None => self.inner.settings.cell.clone(),
        })
    }

    pub(crate) fn signup_name_for(&self, host: &str) -> String {
        self.with_signup_choice(|choice| {
            if let Some(choice) = choice.filter(|choice| choice.cell == host) {
                choice.server.clone()
            } else if self.inner.settings.cell.host == host {
                self.inner.settings.server.clone()
            } else {
                host.to_owned()
            }
        })
    }

    fn with_signup_choice<T>(&self, read: impl FnOnce(Option<&Choice>) -> T) -> T {
        let choice = self.inner.signup_choice.lock();
        read(choice.as_ref().ok().and_then(|choice| choice.as_ref()))
    }

    /// The caller holds the account session lock. No await may separate
    /// updating the file from replacing the in-memory choice.
    pub(crate) fn persist_signup_choice(
        &self,
        _session: &MutexGuard<'_, Option<Session>>,
        choice: Option<Choice>,
    ) -> io::Result<()> {
        let mut held = self
            .inner
            .signup_choice
            .lock()
            .map_err(|_| io::Error::other("signup choice unavailable"))?;
        remember(&self.inner.settings.data_dir, choice.as_ref())?;
        *held = choice;
        Ok(())
    }
}

async fn probe(at: CellAddr) -> Result<Choice, NetError> {
    let roster: Roster = Client::new(at)?
        .get_bounded_json("/v1/cell", PROBE_TIMEOUT, MAX_ROSTER_BYTES)
        .await?;
    if !roster.includes_self() {
        return Err(NetError::Unexpected);
    }
    Ok(Choice {
        cell: roster.host,
        server: roster.server,
    })
}

fn remember(dir: &Path, choice: Option<&Choice>) -> io::Result<()> {
    let path = dir.join(FILE);
    let Some(choice) = choice else {
        return match fs::remove_file(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        };
    };
    let bytes = serde_json::to_vec(choice)?;
    fs::create_dir_all(dir)?;
    let temp = dir.join(format!(".{FILE}.{}.tmp", crate::codec::new_id()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&temp)?;
    let written = file.write_all(&bytes).and_then(|()| file.sync_all());
    drop(file);
    let result = written.and_then(|()| fs::rename(&temp, path));
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

fn server_name(name: &str) -> bool {
    if !valid_host(name) {
        return false;
    }
    let domain = name.split_once(':').map_or(name, |(domain, _)| domain);
    let Some((_, last)) = domain.rsplit_once('.') else {
        return false;
    };
    // A numeric last label makes HTTPS URL parsers reinterpret a name as IPv4.
    !last.bytes().all(|byte| byte.is_ascii_digit())
        && !last
            .strip_prefix("0x")
            .is_some_and(|hex| hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

fn choice_host(name: &str) -> bool {
    // Only real loopback test cells use `localhost:<port>` on disk, and
    // are resolved to HTTP by Core's separately injected test addresses.
    #[cfg(test)]
    if name.starts_with("localhost:") && valid_host(name) {
        return true;
    }
    server_name(name)
}
