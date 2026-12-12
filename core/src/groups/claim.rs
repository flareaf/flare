//! Claim only the selected contacts' key packages, using each one's reach
//! token through this device's cell (ARCHITECTURE.md §4, §7;
//! docs/guidelines/keys.md K2, K11, K12; docs/guidelines/envelopes.md E4).

use std::collections::HashSet;
use std::sync::Arc;

use openmls::prelude::MlsGroup;
use reqwest::Method;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use super::build::{MAX_REFS, fits};
use crate::clock::unix_seconds;
use crate::codec::{b64url, unb64url};
use crate::engine::Core;
use crate::mls::MlsError;
use crate::net::NetError;
use crate::outcome::{CreateGroup, GroupChange, Verification};
use crate::session::{Failure, Net, Session};
use crate::store::{StoreError, contacts, contacts::ContactRow, outbox};
use crate::sync::commit::CommitIntent;
use crate::text::clean_name;
use crate::tokens::{ContactToken, key_package_ref};
use crate::verify::verification;

// The reachable-contact token's entire burst. A device can have up to 29
// older ordinary packages ahead of one with the required MLS capabilities.
const MAX_CLAIMS: usize = 30;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AddedPackage {
    pub identity: String,
    pub bytes: String,
    pub server_ref: String,
}

pub(super) struct Claimed {
    signature: [u8; 32],
    package: AddedPackage,
}

pub(super) fn new_leaves(mut claimed: Vec<Claimed>, group: &MlsGroup) -> Vec<Claimed> {
    let signatures: HashSet<_> = group.members().map(|member| member.signature_key).collect();
    claimed.retain(|held| !signatures.contains(held.signature.as_slice()));
    claimed
}

pub(super) fn invites_any(people: &[Target], present: &HashSet<[u8; 32]>) -> bool {
    people
        .iter()
        .any(|person| !present.contains(&person.identity))
}

pub(super) struct Target {
    id: String,
    name: String,
    identity: [u8; 32],
    token: ContactToken,
}

pub(super) enum ClaimError {
    NotReachable(Vec<String>),
    Unverified(Vec<String>),
    Spent(String),
    Outdated(String),
    Full,
    Failure(Failure),
}

impl From<ClaimError> for CreateGroup {
    fn from(error: ClaimError) -> Self {
        match error {
            ClaimError::NotReachable(names) => Self::NotReachable { names },
            ClaimError::Unverified(names) => Self::Unverified { names },
            ClaimError::Spent(name) => Self::Spent { names: vec![name] },
            ClaimError::Outdated(name) => Self::Outdated { names: vec![name] },
            ClaimError::Full => Self::Full,
            ClaimError::Failure(failure) => super::create_failure(failure),
        }
    }
}

impl From<ClaimError> for GroupChange {
    fn from(error: ClaimError) -> Self {
        match error {
            ClaimError::NotReachable(names) => Self::NotReachable { names },
            ClaimError::Unverified(names) => Self::Unverified { names },
            ClaimError::Spent(name) | ClaimError::Outdated(name) => {
                Self::NotReachable { names: vec![name] }
            }
            ClaimError::Full => Self::Full,
            ClaimError::Failure(failure) => super::change_failure(failure),
        }
    }
}

pub(super) fn label(name: Option<&str>) -> String {
    name.and_then(clean_name)
        .unwrap_or_else(|| "Unknown contact".to_owned())
}

/// Resolve the opaque ids to active contacts before consuming any packages.
/// A contact already present is not a new invite from this picker.
pub(super) fn select(
    session: &Session,
    ids: &[String],
    present: &HashSet<[u8; 32]>,
    sensitive: bool,
    leaves: usize,
) -> Result<Result<Vec<Target>, ClaimError>, Failure> {
    let account = session.account()?;
    let conn = session.store.conn();
    let mut seen = HashSet::new();
    let (mut targets, mut missing, mut unverified) = (Vec::new(), Vec::new(), Vec::new());
    for id in ids {
        if !seen.insert(id.as_str()) {
            continue;
        }
        let held = contacts::row_by_id(conn, id)?;
        let name = label(held.as_ref().and_then(|row| row.name.as_deref()));
        let Some(held) = held.filter(|row| !row.blocked && row.identity != session.identity) else {
            missing.push(name);
            continue;
        };
        if present.contains(&held.identity) {
            continue;
        }
        let Some(token) = held
            .reach
            .as_deref()
            .and_then(ContactToken::parse)
            .filter(|token| token.host == account.cell_host || account.cells.contains(&token.host))
        else {
            missing.push(name);
            continue;
        };
        if sensitive && verification(&held) != Verification::Verified {
            unverified.push(name);
            continue;
        }
        targets.push(Target {
            id: id.clone(),
            name,
            identity: held.identity,
            token,
        });
    }
    Ok(if !missing.is_empty() {
        Err(ClaimError::NotReachable(missing))
    } else if !unverified.is_empty() {
        Err(ClaimError::Unverified(unverified))
    } else if !fits(leaves, targets.len()) {
        Err(ClaimError::Full)
    } else {
        Ok(targets)
    })
}

/// Recheck mutable contact trust and reach after the unlocked claims.
pub(super) fn recheck(
    conn: &Connection,
    people: &[Target],
    present: &HashSet<[u8; 32]>,
    sensitive: bool,
) -> Result<Result<(), ClaimError>, StoreError> {
    let (mut missing, mut unverified) = (Vec::new(), Vec::new());
    for person in people
        .iter()
        .filter(|person| !present.contains(&person.identity))
    {
        let current = contacts::row_by_id(conn, &person.id)?;
        let Some(current) = current.filter(|row| row.identity == person.identity && has_reach(row))
        else {
            missing.push(person.name.clone());
            continue;
        };
        if sensitive && verification(&current) != Verification::Verified {
            unverified.push(person.name.clone());
        }
    }
    Ok(if !missing.is_empty() {
        Err(ClaimError::NotReachable(missing))
    } else if !unverified.is_empty() {
        Err(ClaimError::Unverified(unverified))
    } else {
        Ok(())
    })
}

fn has_reach(row: &ContactRow) -> bool {
    !row.blocked && row.reach.is_some()
}

/// An established member's additional device does not require contact trust.
/// Call this only for identities not yet in the group's pre-commit roster.
pub(super) fn require_invitable(
    conn: &Connection,
    identity: &[u8; 32],
    sensitive: bool,
) -> Result<(), Failure> {
    let row = contacts::row_by_identity(conn, identity)?
        .filter(has_reach)
        .ok_or(Failure::Policy)?;
    if sensitive && verification(&row) != Verification::Verified {
        return Err(Failure::Unverified);
    }
    Ok(())
}

#[derive(Deserialize)]
pub(crate) struct ClaimReply {
    pub(crate) identity_key: String,
    pub(crate) key_packages: Vec<String>,
}

pub(super) async fn all(
    core: &Core,
    net: &Arc<Net>,
    targets: &[Target],
    leaves: usize,
) -> Result<Vec<Claimed>, ClaimError> {
    let mut packages = Vec::new();
    for target in targets {
        packages.extend(claim(core, net, target).await?);
        if !fits(leaves, packages.len()) {
            return Err(ClaimError::Full);
        }
    }
    Ok(packages)
}

async fn claim(core: &Core, net: &Arc<Net>, target: &Target) -> Result<Vec<Claimed>, ClaimError> {
    let bearer = target.token.text();
    let identity = b64url(&target.identity);
    for _ in 0..MAX_CLAIMS {
        let reply = net
            .bearer(Method::POST, "/v1/key-packages/claim", &bearer, None, &[])
            .await
            .map_err(|error| {
                if error.is(401, "contact_token") {
                    ClaimError::Spent(target.name.clone())
                } else {
                    ClaimError::Failure(error.into())
                }
            })?;
        let reply: ClaimReply = reply
            .json()
            .map_err(|error| ClaimError::Failure(error.into()))?;
        if reply.identity_key != identity {
            return Err(ClaimError::Failure(NetError::Unexpected.into()));
        }
        if reply.key_packages.is_empty() {
            return Err(ClaimError::NotReachable(vec![target.name.clone()]));
        }
        let packages = core
            .with_session(|session| {
                if !Arc::ptr_eq(&session.net, net) {
                    return Err(Failure::State);
                }
                let mut packages = Vec::new();
                let mut seen = HashSet::new();
                for text in reply.key_packages {
                    let bytes = unb64url(&text).ok_or(Failure::Mls)?;
                    let package = match session.mls.claimed_person_package(&bytes, &target.identity)
                    {
                        Ok(package) => package,
                        Err(MlsError::Outdated) => continue,
                        Err(failure) => return Err(failure.into()),
                    };
                    let signature: [u8; 32] = package
                        .leaf_node()
                        .signature_key()
                        .as_slice()
                        .try_into()
                        .map_err(|_| Failure::Mls)?;
                    if seen.insert(signature) {
                        packages.push(Claimed {
                            signature,
                            package: AddedPackage {
                                identity: identity.clone(),
                                bytes: text,
                                server_ref: key_package_ref(&bytes, &target.token.host),
                            },
                        });
                    }
                }
                Ok(packages)
            })
            .await
            .map_err(ClaimError::Failure)?;
        if !packages.is_empty() {
            return Ok(packages);
        }
    }
    Err(ClaimError::Outdated(target.name.clone()))
}

/// Persist the whole batch together, without staging MLS or waiting for I/O.
pub(super) fn queue_add(
    conn: &Connection,
    chat_id: &str,
    packages: Vec<Claimed>,
) -> Result<(), StoreError> {
    let mut pending = packages.into_iter().map(|held| held.package);
    let now = unix_seconds();
    while let Some(first) = pending.next() {
        let key_packages = std::iter::once(first)
            .chain(pending.by_ref().take(MAX_REFS - 1))
            .collect();
        outbox::queue_intent(conn, chat_id, &CommitIntent::Add { key_packages }, now)?;
    }
    Ok(())
}
