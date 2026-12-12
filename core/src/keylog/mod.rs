//! Client of the key-transparency log, without network or storage I/O
//! (ARCHITECTURE.md D11; docs/guidelines/keys.md K5, K6).

mod leaf;
mod monitor;
mod tree;
mod verify;

#[cfg(test)]
mod tests;

#[cfg(test)]
use monitor::Report;
pub(crate) use monitor::{Act, Kept, Monitor, Seen, Step, report};
pub(crate) use verify::{Binding, Trust, opening, pin};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct LogHead {
    pub size: u64,
    pub root: String,
    pub as_of: String,
    pub signature: String,
    pub consistency: Vec<String>,
    pub vrf_key: String,
}

#[derive(Deserialize)]
pub(crate) struct LogProof {
    pub head: LogHead,
    pub index: u64,
    pub inclusion: Vec<String>,
    pub vrf_proof: String,
    pub opening: String,
}

#[derive(Deserialize)]
pub(crate) struct HandleRecord {
    pub handle: String,
    pub identity_key: String,
    pub home: String,
    pub log_proof: LogProof,
}

#[derive(Deserialize)]
pub(crate) struct LeavesPage {
    pub start: u64,
    pub leaves: Vec<String>,
    pub frontier: Vec<String>,
    pub head: LogHead,
}

#[derive(Deserialize)]
pub(crate) struct Taken {
    pub slot: String,
    pub vrf_proof: String,
}

fn bytes<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != (N * 4).div_ceil(3) {
        return None;
    }
    crate::codec::unb64url(text)?.try_into().ok()
}
