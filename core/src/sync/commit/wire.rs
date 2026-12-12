//! Wire representation of an ordered group commit (docs/guidelines/delivery.md D15–D17).

use openmls::prelude::MlsGroup;
use serde::Serialize;

use super::{Built, BuiltCommit};
use crate::codec::b64url;
use crate::mls::Commit;
use crate::session::{Failure, Session};
use crate::tokens::delivery_token_hash;

#[derive(Serialize)]
struct Welcome {
    key_package_refs: Vec<String>,
    welcome: String,
}

#[derive(Serialize)]
struct CommitBody<'a> {
    epoch: u64,
    commit: String,
    welcomes: &'a [Welcome],
    removed: &'a [String],
    next_delivery_token_hash: String,
}

pub(super) fn encode(
    session: &Session,
    group: &MlsGroup,
    built: Commit,
    refs: Vec<String>,
    token: Vec<u8>,
    epoch: u64,
) -> Result<BuiltCommit, Failure> {
    let welcome = built.welcome.map(|bytes| Welcome {
        key_package_refs: refs,
        welcome: b64url(&bytes),
    });
    let next = session.mls.next_token(group)?;
    let body = serde_json::to_vec(&CommitBody {
        epoch,
        commit: b64url(&built.commit),
        welcomes: welcome.as_slice(),
        removed: &built.removed_refs,
        next_delivery_token_hash: delivery_token_hash(&next),
    })
    .map_err(|_| Failure::State)?;
    Ok(BuiltCommit::Ready(Built { token, body, epoch }))
}
