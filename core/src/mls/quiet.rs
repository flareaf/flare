//! Signed GroupInfo inside an encrypted own-group Welcome (envelopes.md E4,
//! ARCHITECTURE.md D5, §8). A newly admitted leaf hasn't seen old Removes.

use std::collections::BTreeSet;

use openmls::extensions::{Extension, ExtensionType, Extensions, UnknownExtension};
use openmls::messages::group_info::GroupInfo;
use openmls::prelude::{Capabilities, MlsGroup};

use super::MlsError;

const TYPE_ID: u16 = 0xF1A4;
pub(super) const KIND: ExtensionType = ExtensionType::Unknown(TYPE_ID);
const KEY_BYTES: usize = 32;

pub(super) fn extension(keys: &BTreeSet<[u8; KEY_BYTES]>) -> Extension {
    Extension::Unknown(
        TYPE_ID,
        UnknownExtension(keys.iter().flatten().copied().collect()),
    )
}

pub(super) fn read(
    extensions: &Extensions<GroupInfo>,
) -> Result<Option<BTreeSet<[u8; KEY_BYTES]>>, MlsError> {
    let Some(raw) = extensions.unknown(TYPE_ID) else {
        return Ok(None);
    };
    let (keys, rest) = raw.0.as_chunks::<KEY_BYTES>();
    if !rest.is_empty() || keys.windows(2).any(|pair| pair[0] >= pair[1]) {
        return Err(MlsError::Policy);
    }
    Ok(Some(keys.iter().copied().collect()))
}

pub(crate) fn supports(capabilities: &Capabilities) -> bool {
    capabilities.extensions().contains(&KIND)
}

pub(crate) fn needs_update(group: &MlsGroup) -> bool {
    group
        .own_leaf_node()
        .is_some_and(|leaf| !supports(leaf.capabilities()))
}

pub(crate) fn survivors_can_hold(group: &MlsGroup, retiring: impl Fn(&[u8]) -> bool) -> bool {
    group
        .treesync()
        .full_leaves()
        .all(|(_, leaf)| supports(leaf.capabilities()) || retiring(leaf.signature_key().as_slice()))
}
