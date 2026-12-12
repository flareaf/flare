//! Upgrade a pre-F1 1:1 in place. Each device asks its own cell only for
//! its mailbox reference, then tells the authenticated peer inside MLS.
//! The commit is safe only after both leaves support the context and the
//! peer proves it stored the reference pair (envelopes.md E1, E4; delivery.md D15).

use std::{sync::Arc, time::Duration};

use openmls::prelude::MlsGroup;
use reqwest::Method;
use rusqlite::Connection;
use serde::Deserialize;

use crate::clock::unix_millis;
use crate::codec::{b64url, new_id, sha256, unb64url};
use crate::content::{Body, Envelope};
use crate::credential::Kind;
use crate::engine::{Core, Loaded};
use crate::mls::{self, LeafRefs};
use crate::outcome::ChatKind;
use crate::session::{Failure, Net, Session};
use crate::store::chats::{self, Chat, ChatState};
use crate::store::{StoreError, legacy_refs, outbox};
use crate::sync::commit::CommitIntent;

#[cfg(not(test))]
const OFFER_RETRY_SECS: u64 = 30;
#[cfg(test)]
const OFFER_RETRY_SECS: u64 = 1;

#[derive(Deserialize)]
struct OwnReference {
    member_ref: String,
}

struct Lookup {
    net: Arc<Net>,
    chat_id: String,
    group_id: String,
    mls_group_id: Vec<u8>,
    epoch: u64,
}

enum Prepared {
    Skip,
    Pending,
    Lookup(Lookup),
}

struct Participants {
    own: [u8; 32],
    peer: [u8; 32],
}

impl Core {
    pub(crate) async fn run_legacy_upgrades(&self) {
        loop {
            match self.upgrade_legacy_chats().await {
                Ok(true) => {
                    tokio::select! {
                        () = self.inner.legacy_wake.notified() => (),
                        () = tokio::time::sleep(Duration::from_secs(OFFER_RETRY_SECS)) => (),
                    }
                }
                Ok(false) => self.inner.legacy_wake.notified().await,
                Err(error) => tokio::time::sleep(crate::sync::upkeep_delay(&error)).await,
            }
        }
    }

    /// An unfinished exchange asks the supervisor to schedule another pass.
    pub(crate) async fn upgrade_legacy_chats(&self) -> Result<bool, Failure> {
        let ids = {
            let (guard, loaded) = self.session().await;
            let (Loaded::Ready, Some(session)) = (loaded, guard.as_ref()) else {
                return Ok(false);
            };
            if session.net.device_id().is_none() {
                return Ok(false);
            }
            legacy_refs::candidates(session.store.conn())?
        };
        let mut pending = false;
        for id in ids {
            let now = self.inner.retry_clock.seconds();
            let prepared = self
                .with_session(|session| prepare(session, &id, now))
                .await?;
            let retry = match prepared {
                Prepared::Skip => false,
                Prepared::Pending => true,
                Prepared::Lookup(lookup) => self.fetch_legacy_ref(lookup).await?,
            };
            if retry {
                self.inner.wake.notify_one();
                pending = true;
            }
        }
        Ok(pending)
    }

    async fn fetch_legacy_ref(&self, lookup: Lookup) -> Result<bool, Failure> {
        let path = format!("/v1/groups/{}/self-reference", lookup.group_id);
        let reply = match lookup.net.signed(Method::GET, &path, None, &[]).await {
            Ok(reply) => reply,
            Err(Failure::Net(error)) if error.is(404, "group") => return Ok(false),
            Err(error) => return Err(error),
        };
        let found: OwnReference = reply.json()?;
        if ref_host(&found.member_ref) != Some(lookup.net.client.cell().host.as_str()) {
            return Err(Failure::Policy);
        }
        let now = self.inner.retry_clock.seconds();
        self.with_session(|session| {
            if !Arc::ptr_eq(&session.net, &lookup.net) {
                return Err(Failure::State);
            }
            let Some((chat, group)) = legacy_chat(session, &lookup.chat_id)? else {
                return Ok(false);
            };
            if chat.group_id.as_deref() != Some(lookup.group_id.as_str())
                || chat.mls_group_id != lookup.mls_group_id
            {
                return Ok(false);
            }
            if group.epoch().as_u64() != lookup.epoch {
                return Ok(true);
            }
            let Some(devices) = participants(session.identity, &chat, &group)? else {
                return Ok(false);
            };
            let reference = if let Some(reference) =
                legacy_refs::get(session.store.conn(), &chat.id, &devices.own)?
            {
                reference
            } else {
                session.save(|tx| {
                    legacy_refs::record(tx, &chat.id, &devices.own, &found.member_ref)
                })?;
                found.member_ref
            };
            prepare_exchange(session, &chat, &group, &devices, reference, now)?;
            Ok(true)
        })
        .await
    }
}

fn prepare(session: &mut Session, id: &str, now: u64) -> Result<Prepared, Failure> {
    let Some((chat, group)) = legacy_chat(session, id)? else {
        return Ok(Prepared::Skip);
    };
    let Some(devices) = participants(session.identity, &chat, &group)? else {
        return Ok(Prepared::Skip);
    };
    if let Some(reference) = legacy_refs::get(session.store.conn(), id, &devices.own)? {
        prepare_exchange(session, &chat, &group, &devices, reference, now)?;
        return Ok(Prepared::Pending);
    }
    Ok(Prepared::Lookup(Lookup {
        net: Arc::clone(&session.net),
        chat_id: chat.id,
        group_id: chat.group_id.ok_or(Failure::State)?,
        mls_group_id: chat.mls_group_id,
        epoch: group.epoch().as_u64(),
    }))
}

fn legacy_chat(session: &Session, id: &str) -> Result<Option<(Chat, MlsGroup)>, Failure> {
    let Some(chat) = chats::by_id(session.store.conn(), id)?.filter(|chat| {
        chat.kind == ChatKind::Person && chat.state == ChatState::Active && chat.group_id.is_some()
    }) else {
        return Ok(None);
    };
    let Some(group) = session.mls.load_group(&chat.mls_group_id)? else {
        return Ok(None);
    };
    if !group.is_active() || !mls::is_legacy(&group)? {
        return Ok(None);
    }
    Ok(Some((chat, group)))
}

fn prepare_exchange(
    session: &mut Session,
    chat: &Chat,
    group: &MlsGroup,
    devices: &Participants,
    reference: String,
    now: u64,
) -> Result<(), Failure> {
    let conn = session.store.conn();
    let epoch = group.epoch().as_u64();
    if outbox::commit_waiting(conn, &chat.id)? {
        return Ok(());
    }
    let refresh = mls::legacy_needs_update(group);
    let tag = legacy_refs::get(conn, &chat.id, &devices.peer)?
        .and_then(|peer| devices.refs(&reference, &peer))
        .map(|refs| pair_tag(group, &refs))
        .transpose()?;
    if let Some(tag) = &tag
        && mls::legacy_ready(group)
        && legacy_refs::acknowledged(conn, &chat.id, &devices.peer, tag)?
        && !legacy_refs::commit_failed(conn, &chat.id, &CommitIntent::UpgradeDirect, epoch)?
    {
        return super::queue(session, &chat.id, &CommitIntent::UpgradeDirect);
    }
    if let Some(retry) = legacy_refs::retry_state(conn, &chat.id, &devices.own, epoch)?
        && retry_due(&retry, now)
    {
        let envelope = Envelope::new(
            new_id(),
            unix_millis(),
            Body::DeliveryRef {
                member_ref: reference,
                pair: tag,
            },
        );
        let bytes = envelope.to_bytes().map_err(|_| StoreError::Db)?;
        session.save(|tx| {
            legacy_refs::queue_offer(
                tx,
                &chat.id,
                &devices.own,
                &bytes,
                epoch,
                now,
                retry.attempts.saturating_add(1),
            )
        })?;
    }
    if refresh
        && !legacy_refs::commit_failed(
            session.store.conn(),
            &chat.id,
            &CommitIntent::Update,
            epoch,
        )?
    {
        return super::queue(session, &chat.id, &CommitIntent::Update);
    }
    Ok(())
}

fn retry_due(retry: &legacy_refs::Retry, now: u64) -> bool {
    let wait = (OFFER_RETRY_SECS << retry.attempts.saturating_sub(1).min(10)).min(6 * 60 * 60);
    retry
        .queued_at
        .is_none_or(|at| now < at || now - at >= wait)
}
fn participants(
    identity: [u8; 32],
    chat: &Chat,
    group: &MlsGroup,
) -> Result<Option<Participants>, Failure> {
    let mut own = None;
    let mut peer = None;
    for member in mls::members(group) {
        let (index, leaf) = member?;
        if leaf.kind != Kind::Device {
            return Ok(None);
        }
        if index == group.own_leaf_index() && leaf.identity == identity {
            own = Some(leaf.subject_key);
        } else if peer.is_none()
            && leaf.identity != identity
            && chat.peer_identity.as_deref() == Some(leaf.identity.as_slice())
        {
            peer = Some(leaf.subject_key);
        } else {
            return Ok(None);
        }
    }
    Ok(own
        .zip(peer)
        .filter(|(own, peer)| own != peer)
        .map(|(own, peer)| Participants { own, peer }))
}

impl Participants {
    fn refs(&self, own: &str, peer: &str) -> Option<LeafRefs> {
        (own != peer).then(|| {
            LeafRefs(
                [
                    (b64url(&self.own), own.to_owned()),
                    (b64url(&self.peer), peer.to_owned()),
                ]
                .into_iter()
                .collect(),
            )
        })
    }

    fn stored_refs(&self, conn: &Connection, chat: &str) -> Result<Option<LeafRefs>, StoreError> {
        let Some(own) = legacy_refs::get(conn, chat, &self.own)? else {
            return Ok(None);
        };
        let peer = legacy_refs::get(conn, chat, &self.peer)?;
        Ok(peer.and_then(|peer| self.refs(&own, &peer)))
    }
}

/// The ordered map names each leaf as well as its reference. Bind the
/// acknowledgement to the MLS group, but not to a capability-only epoch.
fn pair_tag(group: &MlsGroup, refs: &LeafRefs) -> Result<String, StoreError> {
    let bytes = serde_json::to_vec(&(
        "flare legacy delivery refs v1",
        group.group_id().as_slice(),
        &refs.0,
    ))
    .map_err(|_| StoreError::Db)?;
    Ok(b64url(&sha256(&bytes)))
}

/// A peer commit needs our authenticated pair; our own commit also needs
/// proof that the peer already durably stored the same pair.
pub(crate) fn authenticated_refs(
    session: &Session,
    chat: &Chat,
    group: &MlsGroup,
) -> Result<Option<LeafRefs>, Failure> {
    let Some(devices) = participants(session.identity, chat, group)? else {
        return Ok(None);
    };
    Ok(devices.stored_refs(session.store.conn(), &chat.id)?)
}

pub(crate) fn agreed_refs(
    session: &Session,
    chat: &Chat,
    group: &MlsGroup,
) -> Result<Option<LeafRefs>, Failure> {
    let Some(devices) = participants(session.identity, chat, group)? else {
        return Ok(None);
    };
    let conn = session.store.conn();
    let Some(refs) = devices.stored_refs(conn, &chat.id)? else {
        return Ok(None);
    };
    let tag = pair_tag(group, &refs)?;
    Ok(legacy_refs::acknowledged(conn, &chat.id, &devices.peer, &tag)?.then_some(refs))
}

/// Store only the authenticated leaf's own reference. An acknowledgement
/// counts only if its tag matches the locally stored pair.
pub(crate) fn accept_offer(
    session: &mut Session,
    chat: &Chat,
    leaf: &[u8; 32],
    reference: &str,
    pair: Option<&str>,
    seq: u64,
) -> Result<bool, Failure> {
    let account = session.account()?;
    let trusted = ref_host(reference).is_some_and(|host| {
        host == account.cell_host || account.cells.iter().any(|cell| cell == host)
    });
    let current = if trusted
        && let Some((current, group)) = legacy_chat(session, &chat.id)?
        && let Some(devices) = participants(session.identity, &current, &group)?
        && &devices.peer == leaf
    {
        Some((group, devices))
    } else {
        None
    };
    session.save(|tx| {
        crate::store::account::set_since(tx, seq)?;
        let Some((group, devices)) = current else {
            return Ok(false);
        };
        let learned = legacy_refs::record(tx, &chat.id, leaf, reference)?;
        if learned {
            legacy_refs::retry_offer(tx, &chat.id, &devices.own)?;
        }
        let acknowledged = if let Some(tag) = pair
            && let Some(refs) = devices.stored_refs(tx, &chat.id)?
            && refs
                .0
                .get(&b64url(leaf))
                .is_some_and(|held| held == reference)
            && pair_tag(&group, &refs)? == tag
        {
            legacy_refs::acknowledge(tx, &chat.id, leaf, tag)?
        } else {
            false
        };
        Ok(learned || acknowledged)
    })
}

fn ref_host(reference: &str) -> Option<&str> {
    let (value, host) = reference.split_once('@')?;
    if value.len() != 43 {
        return None;
    }
    let digest = unb64url(value)?;
    (b64url(&digest) == value && !host.is_empty()).then_some(host)
}
