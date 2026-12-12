//! Let the cell register an opaque delivery group before queuing its adds.
//! Names, settings and the roster stay on devices (ARCHITECTURE.md §1, §7;
//! docs/guidelines/envelopes.md E2; docs/guidelines/delivery.md D15, D20).

use std::collections::HashSet;
use std::sync::Arc;

use reqwest::Method;
use serde::Deserialize;
use serde_json::json;

use super::{apply, claim, create_failure, load_group};
use crate::clock::unix_millis;
use crate::codec::{b64url, new_id, random};
use crate::engine::Core;
use crate::messages::privacy;
use crate::mls::GroupState;
use crate::net::{Body, NetError};
use crate::outcome::{ChatKind, CreateGroup, Event};
use crate::session::{Failure, Net, Session};
use crate::store::{chats, messages};
use crate::text::clean_name;
use crate::tokens::{delivery_token_hash, key_package_ref};

#[derive(Deserialize)]
struct Registered {
    group_id: String,
    epoch: u64,
}

pub(crate) fn creation_key() -> String {
    b64url(&random::<32>())
}

/// The same opaque creation request for every chat kind. A separate route
/// for own groups would tell the cell which groups contain only devices.
pub(crate) async fn register(
    net: &Net,
    key: &str,
    member_ref: &str,
    token_hash: &str,
) -> Result<String, Failure> {
    let body = Body::json(&json!({
        "member_ref": member_ref,
        "delivery_token_hash": token_hash,
    }))?;
    let reply = net
        .signed(
            Method::PUT,
            &format!("/v1/groups/creation/{key}"),
            Some(body),
            &[],
        )
        .await?;
    let registered: Registered = reply.json()?;
    if !matches!(reply.status, 200 | 201) || registered.epoch != 0 {
        return Err(NetError::Unexpected.into());
    }
    Ok(registered.group_id)
}

impl Core {
    pub async fn create_group(
        &self,
        name: &str,
        contact_ids: &[String],
        sensitive: bool,
    ) -> CreateGroup {
        self.create_from_contacts(name, contact_ids, sensitive)
            .await
            .unwrap_or_else(create_failure)
    }

    async fn create_from_contacts(
        &self,
        name: &str,
        ids: &[String],
        sensitive: bool,
    ) -> Result<CreateGroup, Failure> {
        let Some(name) = clean_name(name) else {
            return Ok(CreateGroup::InvalidName);
        };
        if ids.is_empty() {
            return Ok(CreateGroup::NoMembers);
        }
        let plan = self
            .with_session(|session| {
                Ok(claim::select(session, ids, &HashSet::new(), sensitive, 1)?
                    .map(|targets| (Arc::clone(&session.net), targets)))
            })
            .await?;
        let (net, targets) = match plan {
            Ok(plan) => plan,
            Err(error) => return Ok(error.into()),
        };
        let packages = match claim::all(self, &net, &targets, 1).await {
            Ok(packages) => packages,
            Err(error) => return Ok(error.into()),
        };
        self.start_group(&net, &name, sensitive, &targets, packages)
            .await
    }

    /// Store MLS epoch zero with a hidden chat, register its routing data,
    /// then expose the chat and queue the whole batch together.
    async fn start_group(
        &self,
        net: &Arc<Net>,
        name: &str,
        sensitive: bool,
        targets: &[claim::Target],
        packages: Vec<claim::Claimed>,
    ) -> Result<CreateGroup, Failure> {
        let plan = self
            .with_session(|session| {
                if !Arc::ptr_eq(&session.net, net) || session.net.device_id().is_none() {
                    return Err(Failure::State);
                }
                if let Err(error) =
                    claim::recheck(session.store.conn(), targets, &HashSet::new(), sensitive)?
                {
                    return Ok(Err(error));
                }
                let mut state = GroupState::new(name, &session.identity, 1 + targets.len());
                state.sensitive = sensitive;
                state.agents = privacy::new_group_agents(session.store.conn())?;
                Ok(Ok(prepare(session, &state)?))
            })
            .await?;
        let (chat_id, member_ref, token_hash) = match plan {
            Ok(plan) => plan,
            Err(error) => return Ok(error.into()),
        };
        let group_id = match register(net, &creation_key(), &member_ref, &token_hash).await {
            Ok(id) => id,
            Err(failure) => {
                self.discard_unregistered(net, &chat_id).await?;
                return Err(failure);
            }
        };
        let created = self
            .with_session(|session| {
                if !Arc::ptr_eq(&session.net, net) {
                    return Err(Failure::State);
                }
                let chat = chats::by_id(session.store.conn(), &chat_id)?.ok_or(Failure::State)?;
                let group = load_group(session, &chat)?;
                let me = session.identity;
                session.save(|tx| {
                    chats::set_group(tx, &chat_id, &group_id)?;
                    let mut events = apply::refresh(tx, &me, &chat, &group, None, &[], None)?;
                    let stored = messages::system_line(
                        tx,
                        &chat_id,
                        messages::System::GroupCreated {
                            by: me,
                            name: name.to_owned(),
                        },
                        unix_millis(),
                    )?;
                    let names = crate::store::members::names(tx, &chat_id)?;
                    let mut lines = vec![crate::chats::message(&stored, &names, &me)];
                    claim::queue_add(tx, &chat_id, packages)?;
                    if let Some(stored) = crate::messages::timer::apply_default(tx, &chat_id, &me)?
                    {
                        lines.push(crate::chats::message(&stored, &names, &me));
                    }
                    events.push(Event::MessagesChanged {
                        chat_id: chat_id.clone(),
                        messages: lines,
                    });
                    Ok(events)
                })
            })
            .await;
        let events = match created {
            Ok(events) => events,
            Err(error) => {
                self.discard_unregistered(net, &chat_id).await?;
                return Err(error);
            }
        };
        self.wake_own_admission_for_chat();
        for event in events {
            self.emit(event);
        }
        self.inner.wake.notify_one();
        Ok(CreateGroup::Started { chat_id })
    }

    pub(crate) async fn discard_unregistered(
        &self,
        net: &Arc<Net>,
        chat_id: &str,
    ) -> Result<(), Failure> {
        self.with_session(|session| {
            if !Arc::ptr_eq(&session.net, net) {
                return Err(Failure::State);
            }
            let Some(chat) = chats::by_id(session.store.conn(), chat_id)? else {
                return Ok(());
            };
            if let Some(mut group) = session.mls.load_group(&chat.mls_group_id)?
                && group.delete(session.mls.storage()).is_err()
            {
                session.discard();
                return Err(Failure::Mls);
            }
            session.save(|tx| chats::delete(tx, chat_id))
        })
        .await
    }
}

fn prepare(session: &mut Session, state: &GroupState) -> Result<(String, String, String), Failure> {
    let account = session.account()?;
    let member_ref = key_package_ref(&random::<32>(), &account.cell_host);
    let result = prepare_inner(session, state, &member_ref);
    if result.is_err() {
        session.discard();
    }
    result.map(|(chat_id, hash)| (chat_id, member_ref, hash))
}

fn prepare_inner(
    session: &mut Session,
    state: &GroupState,
    member_ref: &str,
) -> Result<(String, String), Failure> {
    let group = session.mls.create_group(Some(state), member_ref)?;
    let token = session.mls.token(&group)?;
    let token_hash = delivery_token_hash(&token);
    let chat_id = new_id();
    session.save(|tx| {
        chats::insert(
            tx,
            &chats::NewChat {
                id: &chat_id,
                group_id: None,
                mls_group_id: group.group_id().as_slice(),
                peer_identity: None,
                name_from_invite: None,
                kind: ChatKind::Group,
            },
            unix_millis(),
        )
    })?;
    Ok((chat_id, token_hash))
}
