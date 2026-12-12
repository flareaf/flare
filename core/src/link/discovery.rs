//! Start at the configured cell, never at a host supplied by a QR or an
//! offer (ARCHITECTURE.md D12–D14; docs/guidelines/cells.md C2, C7).

use serde::Deserialize;

use super::code::WindowId;
use crate::engine::Core;
use crate::net::{CellAddr, Client, NetError};

#[derive(Deserialize)]
pub(crate) struct Roster {
    pub(crate) host: String,
    pub server: String,
    cells: Vec<Peer>,
}

#[derive(Deserialize)]
struct Peer {
    host: String,
}

impl Roster {
    pub(crate) async fn read(client: &Client) -> Result<Self, NetError> {
        let info: Self = client.get("/v1/cell").await?.json()?;
        if info.host != client.cell().host || info.server.is_empty() || !info.includes_self() {
            return Err(NetError::Unexpected);
        }
        Ok(info)
    }

    pub(crate) fn includes_self(&self) -> bool {
        self.contains(&self.host)
    }

    pub(super) fn contains(&self, host: &str) -> bool {
        self.cells.iter().any(|peer| peer.host == host)
    }

    pub(crate) fn hosts(&self) -> Vec<String> {
        self.cells.iter().map(|peer| peer.host.clone()).collect()
    }

    /// Authorize the home and its ids before the client constructs a URL.
    pub(super) fn home(&self, core: &Core, offer: &super::offer::Offer) -> Option<CellAddr> {
        if offer.server != self.server || !self.contains(&offer.cell_host) {
            return None;
        }
        for address in [&offer.own_group_id, &offer.approver_device_id] {
            if WindowId::parse(address)?.host() != offer.cell_host {
                return None;
            }
        }
        Some(core.cell_for(&offer.cell_host))
    }
}
