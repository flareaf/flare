//! Add a registered own device through a signed claim, or remove its
//! exact leaf without removing the person (ARCHITECTURE.md D5, §4;
//! keys.md K2, K11; delivery.md D15–D17).

mod admission;

use std::sync::Arc;

use openmls::prelude::MlsGroup;
use reqwest::Method;

use super::claim::{AddedPackage, ClaimReply};
use crate::codec::{b64url, unb64url};
use crate::credential::Kind;
use crate::engine::Core;
use crate::mls;
use crate::outcome::GroupChange;
use crate::session::{Failure, Net, Session};
use crate::store::chats::{self, Chat, ChatState};
use crate::store::{leaves, outbox};
use crate::sync::commit::CommitIntent;
use crate::tokens::key_package_ref;

impl Core {
    /// Admits one other device of this account. Pending includes a direct
    /// chat still upgrading, or a device without a current package yet.
    pub async fn add_own_device_to_chat(&self, chat_id: &str, subject: &[u8; 32]) -> GroupChange {
        self.add_own_device(chat_id, subject)
            .await
            .unwrap_or_else(super::change_failure)
    }

    async fn add_own_device(&self, id: &str, subject: &[u8; 32]) -> Result<GroupChange, Failure> {
        let mut admission = match self.inner.own_admission.try_lock() {
            Ok(admission) => admission,
            Err(_) => {
                // Rejections and already joined subjects need no claim turn.
                if let Err(report) = self.plan_own_device(id, subject).await? {
                    return Ok(report);
                }
                self.inner.own_admission.lock().await
            }
        };
        let net = match self.plan_own_device(id, subject).await? {
            Ok(net) => net,
            Err(report) => return Ok(report),
        };
        if let Some((_, report)) = admission.waiting() {
            return Ok(report);
        }
        if !self.reach_ready_for_link().await {
            return Ok(GroupChange::Pending);
        }
        let claimed = match signed_claim(&net).await {
            Ok(claimed) => claimed,
            Err(failure) => {
                let _ = admission.defer(&failure);
                return Err(failure);
            }
        };
        let (outcome, queued) = self
            .with_session(|session| queue_claimed(session, &net, id, subject, claimed))
            .await?;
        if queued {
            self.inner.wake.notify_one();
        }
        Ok(outcome)
    }

    async fn plan_own_device(
        &self,
        id: &str,
        subject: &[u8; 32],
    ) -> Result<Result<Arc<Net>, GroupChange>, Failure> {
        self.with_session(|session| {
            let Some((_, group)) = active(session, id)? else {
                return Ok(Err(GroupChange::NotFound));
            };
            if let Some(owned) = scoped_leaf(session, &group, subject)? {
                return Ok(Err(if owned {
                    GroupChange::Done
                } else {
                    GroupChange::NotAllowed
                }));
            }
            if leaves::admission_blocked(session.store.conn(), subject)? {
                return Ok(Err(GroupChange::NotAllowed));
            }
            if mls::is_legacy(&group)? {
                self.inner.legacy_wake.notify_one();
                return Ok(Err(GroupChange::Pending));
            }
            if !super::build::fits(group.members().count(), 1) {
                return Ok(Err(GroupChange::Full));
            }
            if outbox::commit_waiting(session.store.conn(), id)? {
                return Ok(Err(GroupChange::Pending));
            }
            Ok(Ok(Arc::clone(&session.net)))
        })
        .await
    }

    /// Removes just this sibling's leaf in this chat, not its account or
    /// its cell credential. The device-management flow revokes the latter.
    pub async fn remove_own_device_from_chat(
        &self,
        chat_id: &str,
        subject: &[u8; 32],
    ) -> GroupChange {
        let result = self
            .with_session(|session| {
                let Some((chat, group)) = active(session, chat_id)? else {
                    return Ok(GroupChange::NotFound);
                };
                for member in mls::members(&group) {
                    let (index, leaf) = member?;
                    if &leaf.subject_key != subject {
                        continue;
                    }
                    if index == group.own_leaf_index()
                        || leaf.kind != Kind::Device
                        || leaf.identity != session.identity
                        || mls::is_legacy(&group)?
                    {
                        return Ok(GroupChange::NotAllowed);
                    }
                    let intent = CommitIntent::RemoveLeaves {
                        leaves: vec![b64url(subject)],
                    };
                    super::queue(session, &chat.id, &intent)?;
                    return Ok(GroupChange::Pending);
                }
                Ok(GroupChange::NotFound)
            })
            .await;
        if matches!(result, Ok(GroupChange::Pending)) {
            self.inner.wake.notify_one();
        }
        result.unwrap_or_else(super::change_failure)
    }
}

pub(crate) async fn signed_claim(net: &Net) -> Result<ClaimReply, Failure> {
    Ok(net
        .signed(Method::POST, "/v1/key-packages/claim", None, &[])
        .await?
        .json()?)
}

fn checked_subject(session: &Session, bytes: &[u8]) -> Option<[u8; 32]> {
    let package = session
        .mls
        .claimed_person_package(bytes, &session.identity)
        .ok()?;
    package
        .leaf_node()
        .signature_key()
        .as_slice()
        .try_into()
        .ok()
}

fn queue_claimed(
    session: &mut Session,
    net: &Arc<Net>,
    id: &str,
    subject: &[u8; 32],
    claimed: ClaimReply,
) -> Result<(GroupChange, bool), Failure> {
    if !Arc::ptr_eq(&session.net, net) || claimed.identity_key != b64url(&session.identity) {
        return Err(Failure::State);
    }
    let Some((chat, group)) = active(session, id)? else {
        return Ok((GroupChange::NotFound, false));
    };
    if let Some(owned) = scoped_leaf(session, &group, subject)? {
        return Ok((
            if owned {
                GroupChange::Done
            } else {
                GroupChange::NotAllowed
            },
            false,
        ));
    }
    if leaves::admission_blocked(session.store.conn(), subject)? {
        return Ok((GroupChange::NotAllowed, false));
    }
    if !super::build::fits(group.members().count(), 1) {
        return Ok((GroupChange::Full, false));
    }
    if outbox::commit_waiting(session.store.conn(), id)? {
        return Ok((GroupChange::Pending, false));
    }
    for text in claimed.key_packages {
        let Some(bytes) = unb64url(&text) else {
            continue;
        };
        if checked_subject(session, &bytes).as_ref() == Some(subject) {
            let added = AddedPackage {
                identity: claimed.identity_key,
                bytes: text,
                server_ref: key_package_ref(&bytes, &net.client.cell().host),
            };
            let intent = CommitIntent::Add {
                key_packages: vec![added],
            };
            super::queue(session, &chat.id, &intent)?;
            return Ok((GroupChange::Pending, true));
        }
    }
    Ok((GroupChange::Pending, false))
}

fn active(session: &Session, id: &str) -> Result<Option<(Chat, MlsGroup)>, Failure> {
    let chat = chats::by_id(session.store.conn(), id)?;
    active_target(session, chat)
}

fn active_target(
    session: &Session,
    chat: Option<Chat>,
) -> Result<Option<(Chat, MlsGroup)>, Failure> {
    let chat = chat.filter(|chat| chat.group_id.is_some() && chat.state == ChatState::Active);
    let Some(chat) = chat else { return Ok(None) };
    let group = super::load_group(session, &chat)?;
    Ok(group.is_active().then_some((chat, group)))
}

fn scoped_leaf(
    session: &Session,
    group: &MlsGroup,
    subject: &[u8; 32],
) -> Result<Option<bool>, Failure> {
    let Some(member) = group
        .members()
        .find(|member| member.signature_key == subject.as_slice())
    else {
        return Ok(None);
    };
    let leaf = mls::admitted_leaf(&member.credential, &member.signature_key)?;
    Ok(Some(
        leaf.kind == Kind::Device && leaf.identity == session.identity,
    ))
}
