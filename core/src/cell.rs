//! The cell's public description and the last capabilities it reported;
//! available before sign-up and while offline (ARCHITECTURE.md D9, §7;
//! docs/guidelines/app.md F3; docs/guidelines/delivery.md D13;
//! docs/guidelines/release.md R7, R9).

use std::fs;
use std::path::Path;
use std::sync::Arc;

use serde::Deserialize;

use crate::blob::padme::sealed_len;
use crate::engine::Core;
use crate::media::MAX_SEALED;
use crate::net::{CellAddr, Client, NetError};
use crate::outcome::{Event, ServerInfo};
use crate::session::Net;

// The CLI's cell.json is its offline bootstrap record, not this cache.
const CACHE: &str = "cell-capabilities.json";
/// The private profile (release.md R9), fixed when this crate is compiled;
/// the storefront build never has it, whatever its cell says.
const PRIVATE_LINK_PREVIEWS: bool = cfg!(feature = "private-link-previews");
/// The private profile's mark, kept in the binary so the storefront
/// candidate's check can refuse an executable carrying it (release.md R9;
/// app/scripts/release/manifest.mjs `PROFILE_MARK`).
#[cfg(feature = "private-link-previews")]
const PROFILE_MARK: &str = "flare-build-profile=private-link-previews";

#[derive(Deserialize)]
struct Description {
    host: String,
    server: String,
    #[serde(default)]
    media: bool,
    #[serde(default)]
    calls: bool,
    #[serde(default)]
    agents: bool,
    #[serde(default)]
    link_previews: bool,
    #[serde(default)]
    max_attachment_bytes: Option<u64>,
}

pub(crate) struct CellCache {
    address: CellAddr,
    server: String,
    known: Option<ServerInfo>,
    saved: bool,
    turn_unavailable: bool,
}

impl CellCache {
    pub(crate) fn load(dir: &Path, address: CellAddr, server: String) -> Self {
        let known = fs::read(dir.join(CACHE))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .filter(|info| matches!(info, ServerInfo::Known { cell, .. } if *cell == address.host));
        Self {
            address,
            server,
            saved: known.is_some(),
            known,
            turn_unavailable: false,
        }
    }

    fn answer(&self) -> ServerInfo {
        let mut answer = self.known.clone().unwrap_or_else(|| ServerInfo::Unreached {
            server: self.server.clone(),
            cell: self.address.host.clone(),
        });
        if let ServerInfo::Known {
            calls,
            link_previews,
            ..
        } = &mut answer
        {
            *calls &= !self.turn_unavailable;
            // The cache keeps the raw offer; only a private build shows it.
            *link_previews &= PRIVATE_LINK_PREVIEWS;
            #[cfg(feature = "private-link-previews")]
            std::hint::black_box(PROFILE_MARK);
        }
        answer
    }
}

impl Core {
    /// Public capabilities of the loaded account's cell, or the signup
    /// cell before an account is loaded. Does not open the encrypted store.
    pub async fn server_info(&self) -> ServerInfo {
        let kept = if let Ok(_refresh) = self.inner.cell_refresh.try_lock() {
            let address = self.home();
            if let Some(address) = address
                && let Ok(client) = Client::new(address)
                && let Ok(info) = describe(&client).await
            {
                self.keep_cell(client.cell(), info)
            } else {
                Kept::default()
            }
        } else {
            // An overlapping screen and reconnect share the same answer.
            let _refresh = self.inner.cell_refresh.lock().await;
            Kept::default()
        };
        self.announce(kept);
        self.cached_server_info()
    }

    /// Whether the active account's exact home offers link previews right
    /// now: the fresh positive check origin work makes at Generate and final
    /// enqueue (release.md R9). A storefront build answers false without a
    /// request. No account, a failed read, a cached or offline answer, or an
    /// account erased, replaced or moved during the read never counts, and
    /// such a read updates nothing.
    pub async fn link_previews_fresh(&self) -> bool {
        if !PRIVATE_LINK_PREVIEWS {
            return false;
        }
        let Some(net) = self.active_net().await else {
            return false;
        };
        let _refresh = self.inner.cell_refresh.lock().await;
        let Ok(info) = describe(&net.client).await else {
            return false;
        };
        // Lock order as in account deletion: the cell turn, then the session.
        let session = self.inner.session.lock().await;
        let owned = session
            .as_ref()
            .is_some_and(|session| Arc::ptr_eq(&session.net, &net))
            && !net.access_lost()
            // Erasure pauses local work before it waits to drop the session.
            && !self.inner.erasure.paused()
            && !self.inner.erasure.pending();
        if !owned {
            return false;
        }
        let kept = self.keep_cell(net.client.cell(), info.clone());
        drop(session);
        self.announce(kept);
        kept.home && info.link_previews()
    }

    async fn active_net(&self) -> Option<Arc<Net>> {
        let session = self.inner.session.lock().await;
        session.as_ref().map(|session| Arc::clone(&session.net))
    }

    /// Capability changes wake the work that waits on them; a change seen
    /// only in the link-preview answer refreshes the views, and a baseline
    /// build, which never shows one, hears nothing.
    fn announce(&self, kept: Kept) {
        if kept.wake {
            self.emit(Event::ServerInfoChanged);
        } else if kept.view {
            self.notify_views(Event::ServerInfoChanged);
        }
    }

    fn home(&self) -> Option<CellAddr> {
        self.inner
            .cell
            .lock()
            .ok()
            .map(|state| state.address.clone())
    }

    /// Read the last cell description for an on-device feature gate. No I/O.
    pub fn cached_server_info(&self) -> ServerInfo {
        self.inner
            .cell
            .lock()
            .map(|cache| cache.answer())
            .unwrap_or_else(|_| ServerInfo::Unreached {
                server: self.inner.settings.server.clone(),
                cell: self.inner.settings.cell.host.clone(),
            })
    }

    pub(crate) fn bind_cell(&self, address: &CellAddr, server: Option<&str>) {
        let changed = self.inner.cell.lock().is_ok_and(|mut cache| {
            if cache.address != *address {
                *cache = CellCache::load(
                    &self.inner.settings.data_dir,
                    address.clone(),
                    server.unwrap_or(&address.host).to_owned(),
                );
                true
            } else if let Some(server) = server
                && cache.server != server
            {
                cache.server = server.to_owned();
                cache.known.is_none()
            } else {
                false
            }
        });
        if changed {
            self.emit(Event::ServerInfoChanged);
        }
    }

    /// The largest sealed attachment the account's cell accepts now, read
    /// as [`Core::server_info`] reads it; `None` while media is off.
    pub async fn attachment_limit(&self) -> Option<u64> {
        attachment_limit(&self.server_info().await)
    }

    /// Stands in for the home's next description, as a reconnect reads it.
    #[cfg(test)]
    pub(crate) fn describe_home_as(&self, info: ServerInfo) {
        if let Some(address) = self.home() {
            self.announce(self.keep_cell(&address, info));
        }
    }

    /// Whether the last description enables media; no I/O.
    pub fn media_known(&self) -> bool {
        self.offers(ServerInfo::media)
    }

    /// Whether the last description enables calls; no I/O.
    pub fn calls_known(&self) -> bool {
        self.inner.cell.lock().is_ok_and(|cache| {
            !cache.turn_unavailable && cache.known.as_ref().is_some_and(ServerInfo::calls)
        })
    }

    /// A previously saved offer may be opened before public discovery; a
    /// known refusal still fences live and queued signaling.
    pub(crate) fn calls_disabled(&self) -> bool {
        self.inner.cell.lock().map_or(true, |cache| {
            cache.turn_unavailable
                || matches!(&cache.known, Some(ServerInfo::Known { calls: false, .. }))
        })
    }

    pub(crate) fn turn_unavailable(&self) -> bool {
        self.inner
            .cell
            .lock()
            .is_ok_and(|cache| cache.turn_unavailable)
    }

    pub(crate) fn set_turn_unavailable(&self, address: &CellAddr) -> bool {
        self.inner.cell.lock().is_ok_and(|mut cache| {
            if cache.address != *address || cache.turn_unavailable {
                return false;
            }
            cache.turn_unavailable = true;
            cache.known.as_ref().is_some_and(ServerInfo::calls)
        })
    }

    fn offers(&self, feature: fn(&ServerInfo) -> bool) -> bool {
        self.inner
            .cell
            .lock()
            .is_ok_and(|cache| cache.known.as_ref().is_some_and(feature))
    }

    fn keep_cell(&self, address: &CellAddr, info: ServerInfo) -> Kept {
        if self.inner.erasure.pending() {
            return Kept::default();
        }
        let Ok(mut cache) = self.inner.cell.lock() else {
            return Kept::default();
        };
        if cache.address != *address {
            return Kept::default();
        }
        let changed = cache.known.as_ref() != Some(&info);
        let restored = info.calls() && cache.turn_unavailable;
        cache.turn_unavailable = false;
        if changed || !cache.saved {
            cache.saved = save(&self.inner.settings.data_dir, &info).is_ok();
        }
        #[cfg(feature = "private-link-previews")]
        self.inner
            .previews
            .record_offer(info.link_previews(), info.media());
        let kept = Kept {
            home: true,
            wake: restored
                || changed
                    && cache
                        .known
                        .as_ref()
                        .is_none_or(|known| without_previews(known) != without_previews(&info)),
            view: PRIVATE_LINK_PREVIEWS
                && cache.known.as_ref().is_some_and(ServerInfo::link_previews)
                    != info.link_previews(),
        };
        if changed {
            cache.known = Some(info);
        }
        kept
    }
}

/// What keeping a description changed: whether it was the exact home's,
/// whether a capability other work waits on moved, and whether only the
/// link-preview answer a private build shows did.
#[derive(Clone, Copy, Default)]
struct Kept {
    home: bool,
    wake: bool,
    view: bool,
}

fn without_previews(info: &ServerInfo) -> ServerInfo {
    let mut info = info.clone();
    if let ServerInfo::Known { link_previews, .. } = &mut info {
        *link_previews = false;
    }
    info
}

fn save(dir: &Path, info: &ServerInfo) -> std::io::Result<()> {
    let next = dir.join(format!("{CACHE}.{}.new", std::process::id()));
    let bytes = serde_json::to_vec(info)?;
    fs::create_dir_all(dir)?;
    fs::write(&next, bytes)?;
    fs::rename(next, dir.join(CACHE))
}

async fn describe(client: &Client) -> Result<ServerInfo, NetError> {
    let description: Description = client.get("/v1/cell").await?.json()?;
    if description.host != client.cell().host {
        return Err(NetError::Unexpected);
    }
    Ok(ServerInfo::Known {
        server: description.server,
        cell: description.host,
        media: description.media,
        calls: description.calls,
        link_previews: description.link_previews,
        agents: description.agents,
        max_attachment_bytes: description.max_attachment_bytes,
    })
}

/// The largest sealed attachment `info` admits: none while media is off,
/// else the cell's limit bounded by this core's [`MAX_SEALED`], which is
/// also the answer for a cell that does not say.
pub(crate) fn attachment_limit(info: &ServerInfo) -> Option<u64> {
    match info {
        ServerInfo::Known {
            media: true,
            max_attachment_bytes,
            ..
        } => Some(max_attachment_bytes.map_or(MAX_SEALED, |cell| cell.min(MAX_SEALED))),
        _ => None,
    }
}

/// The largest plain size whose sealed stream fits `limit`: what a refusal
/// tells the sender, so a file that size is never refused.
pub(crate) fn largest_plain(limit: u64) -> u64 {
    let fits = |plain: u64| (1..=limit).contains(&sealed_len(plain));
    if !fits(0) {
        return 0;
    }
    let (mut low, mut high) = (0, limit);
    while low < high {
        let middle = low + (high - low).div_ceil(2);
        if fits(middle) {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    low
}

mod offer;
#[cfg(test)]
#[path = "cell_tests.rs"]
mod tests;
