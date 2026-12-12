//! Device listing, exact MLS leaf lifetime, and local access state
//! (ARCHITECTURE.md D5, §8; docs/guidelines/envelopes.md E2/E4).

mod access;
mod changes;
mod erase;
pub(crate) mod evidence;
mod list;
pub(crate) mod maintenance;
mod outcome;
mod relink;
mod remove;

pub use changes::{EraseDevice, RelinkDevice, RemoveDevice, StartOver};
pub use outcome::{DeviceSummary, Devices};

pub(crate) use list::registered_devices;
pub(crate) use relink::quiet_marker;
