//! Linking another device (ARCHITECTURE.md D5, D12; keys.md K8;
//! envelopes.md E2–E5). The joining and approving sides never share state.

mod approve;
mod code;
mod discovery;
mod install;
mod join;
mod offer;
pub(crate) mod register;
mod upkeep;
mod window;

pub(crate) use approve::Approving;
pub(crate) use code::{address_host, valid_host};
pub(crate) use discovery::Roster;
pub(crate) use join::Joining;

#[cfg(test)]
mod tests;
