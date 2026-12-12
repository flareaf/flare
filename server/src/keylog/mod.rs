//! The key-transparency log (docs/guidelines/keys.md K5, K6; ARCHITECTURE.md
//! D11), version 2: an RFC 6962 Merkle tree whose leaves name each handle
//! and account by its VRF slot and each key by a commitment, with heads the
//! cell key signs. `tree` is the arithmetic, `leaf` the bytes of a leaf,
//! `vrf_key` the directory's VRF key, `log` joins them to the store and the
//! key, and `leaves` serves them.

pub mod leaf;
pub mod leaves;
pub mod log;
pub mod tree;
pub mod vrf_key;
