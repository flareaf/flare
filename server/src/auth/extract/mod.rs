//! Who a request is from (docs/guidelines/keys.md K1): one file per
//! security scheme, each turning that scheme's proof into a caller a
//! handler takes as an argument. `deviceSignature` has two: `device.rs` for
//! a device the cell knows, `signed.rs` for one that is registering.
//! `cellSignature` is `peer.rs`;
//! `contactToken` and `engagementToken` share `bearer.rs`. An
//! extractor that accepts either of two schemes sits in the file of the
//! scheme it tries first.

mod bearer;
mod contact;
mod device;
mod engagement;
mod group;
mod peer;
mod signed;

pub(crate) use bearer::bearer;
pub use contact::{Claimer, ContactGrant};
pub(crate) use device::authenticate_device;
pub use device::{Asker, Caller, Device};
pub use engagement::EngagementBearer;
pub use group::{BlobReader, GroupSender, GroupToken, TokenEpoch};
pub use peer::{PeerAsking, PeerCell};
pub use signed::Signed;
