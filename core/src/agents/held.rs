//! The sponsor sees held sends whole and answers in the private agent room
//! (ARCHITECTURE.md §6; docs/guidelines/envelopes.md E1–E4; wireframe 5.8).

mod authority;
mod review;

pub(crate) use authority::own_agent;
pub(crate) use review::{arrived, claim};

use openmls::prelude::MlsGroup;
use rusqlite::Connection;

use super::held_preview::preview;
use super::outcome::{AgentChatSetting, HeldContent, SetAgentSetting, Verdict, WithoutAsking};
use super::wire::utc_timestamp;
use crate::agent_card::Role;
use crate::clock::{rfc3339, unix_millis};
use crate::codec::new_id;
use crate::content::{Body, Envelope};
use crate::credential::Kind;
use crate::engine::Core;
use crate::outcome::{Event, NeedsYouItem};
use crate::session::{Failure, Session};
use crate::store::agent_activity::{self, Hold, SettingWrite};
use crate::store::{StoreError, agents, chats::Chat, outbox};

const ONE_HOUR: u64 = 3_600;

pub(crate) fn needing(
    conn: &Connection,
    me: &[u8; 32],
    limit: usize,
    after: i64,
) -> Result<Vec<NeedsYouItem>, StoreError> {
    agent_activity::needing(conn, me, limit, after)
}

pub(crate) struct Author<'a> {
    pub key: &'a [u8; 32],
    pub kind: Kind,
    pub me: &'a [u8; 32],
    pub id: &'a str,
    pub at: u64,
}

pub(crate) fn receive(
    conn: &Connection,
    chat: &Chat,
    group: &MlsGroup,
    author: Author<'_>,
    body: Body,
) -> Result<Vec<Event>, StoreError> {
    let Some((agent, card)) = own_agent(conn, chat, group, author.me)? else {
        return Ok(Vec::new());
    };
    let event = match (author.kind, body) {
        (
            Kind::Agent,
            Body::HeldSend {
                send_id,
                conversation,
                content,
            },
        ) if author.key == &agent.key && !send_id.is_empty() => {
            let Some(target) = authority::wire_target(conn, &card, None, &conversation)? else {
                return Ok(Vec::new());
            };
            let Some(content) = preview(content).filter(|content| card.allows(role(content)))
            else {
                return Ok(Vec::new());
            };
            agent_activity::open(
                conn,
                Hold {
                    private_chat: &chat.id,
                    host_id: &send_id,
                    target_chat: &target,
                    content: &content,
                    at: author.at.min(unix_millis()),
                },
            )?
            .then_some(Event::NeedsYouChanged)
        }
        (Kind::Device, body)
            if authority::member(group, author.key)
                .is_some_and(|leaf| leaf.kind == Kind::Device && &leaf.identity == author.me) =>
        {
            receive_control(conn, chat, &agent, &card, &author, body)?
        }
        _ => None,
    };
    Ok(event.into_iter().collect())
}

fn receive_control(
    conn: &Connection,
    chat: &Chat,
    agent: &agents::StoredAgent,
    card: &crate::agent_card::AgentCard,
    author: &Author<'_>,
    body: Body,
) -> Result<Option<Event>, StoreError> {
    match body {
        Body::SendVerdict { send_id, send } if !send_id.is_empty() => {
            Ok(agent_activity::settle(conn, &chat.id, &send_id, send)?
                .then_some(Event::NeedsYouChanged))
        }
        Body::AgentSetting {
            conversation,
            send_without_asking,
            without_asking_until,
            mentions_only,
        } if i64::try_from(author.at).is_ok() => {
            let until = match without_asking_until.as_deref() {
                None => None,
                Some(wire) => match rfc3339(wire) {
                    Some(seconds) => Some(seconds),
                    None => return Ok(None),
                },
            };
            let Some(target) = authority::wire_target(conn, card, Some(chat), &conversation)?
            else {
                return Ok(None);
            };
            Ok(agent_activity::setting_put(
                conn,
                SettingWrite {
                    agent: &agent.key,
                    chat: &target,
                    setting: &AgentChatSetting {
                        send_without_asking,
                        without_asking_until: until,
                        mentions_only,
                    },
                    at: author.at,
                    id: author.id,
                },
            )?
            .then_some(Event::AgentsChanged))
        }
        _ => Ok(None),
    }
}

fn role(content: &HeldContent) -> Role {
    match content {
        HeldContent::Text { .. } => Role::Send,
        HeldContent::Ask { .. } => Role::Ask,
        HeldContent::Media { .. } => Role::SendFiles,
    }
}

impl Core {
    pub async fn approve_send(&self, send_id: &str, without_asking: WithoutAsking) -> Verdict {
        self.send_verdict(send_id, Some(without_asking), None).await
    }

    pub async fn decline_send(&self, send_id: &str) -> Verdict {
        self.send_verdict(send_id, None, None).await
    }

    pub(crate) async fn send_verdict(
        &self,
        send_id: &str,
        approve: Option<WithoutAsking>,
        notification: Option<crate::notify::HeldButton<'_>>,
    ) -> Verdict {
        match self
            .with_session(|session| verdict(session, send_id, approve, notification))
            .await
        {
            Ok((verdict @ Verdict::Sent, setting_changed)) => {
                self.emit(Event::NeedsYouChanged);
                if setting_changed {
                    self.emit(Event::AgentsChanged);
                }
                self.inner.wake.notify_one();
                verdict
            }
            Ok((verdict, _)) => verdict,
            Err(_) => Verdict::Failed,
        }
    }

    pub async fn set_agent_setting(
        &self,
        agent_id: &str,
        chat_id: &str,
        setting: AgentChatSetting,
    ) -> SetAgentSetting {
        match self
            .with_session(|session| set_setting(session, agent_id, chat_id, &setting))
            .await
        {
            Ok(SetAgentSetting::Sent) => {
                self.emit(Event::AgentsChanged);
                self.inner.wake.notify_one();
                SetAgentSetting::Sent
            }
            Ok(outcome) => outcome,
            Err(_) => SetAgentSetting::Failed,
        }
    }
}

fn verdict(
    session: &mut Session,
    id: &str,
    approve: Option<WithoutAsking>,
    notification: Option<crate::notify::HeldButton<'_>>,
) -> Result<(Verdict, bool), Failure> {
    let conn = session.store.conn();
    let Some(hold) = agent_activity::by_local_id(conn, id)? else {
        return Ok((Verdict::Gone, false));
    };
    if notification.is_some_and(|button| button.chat_id != hold.target_chat) {
        return Ok((Verdict::Gone, false));
    }
    let Some((private, agent, card)) = authority::load_room(session, &hold.private_chat)? else {
        return Ok((Verdict::Gone, false));
    };
    let send = approve.is_some();
    let now = unix_millis();
    let setting = if let Some(choice) = approve {
        let Some(conversation) = authority::local_target(conn, &card, None, &hold.target_chat)?
            .filter(|_| card.allows(role(&hold.content)))
        else {
            return Ok((Verdict::Gone, false));
        };
        match choice {
            WithoutAsking::NotYet => None,
            WithoutAsking::OneHour => Some((conversation, Some(now / 1_000 + ONE_HOUR))),
            WithoutAsking::FromNowOn => Some((conversation, None)),
        }
    } else {
        None
    };
    Ok(session.store.tx(|tx| {
        if let Some(button) = notification
            && !crate::notify::actions_allowed(tx, true, button.foreground)?
        {
            return Ok((Verdict::Gone, false));
        }
        if !agent_activity::settle(tx, &private.id, &hold.host_id, send)? {
            return Ok((Verdict::Gone, false));
        }
        let wire = Envelope::new(
            new_id(),
            now,
            Body::SendVerdict {
                send_id: hold.host_id,
                send,
            },
        );
        outbox::queue_control(tx, &private.id, &wire, now / 1_000)?;
        if let Some((conversation, until)) = setting {
            let prior = agent_activity::setting_get(tx, &agent.key, &hold.target_chat)?;
            let value = AgentChatSetting {
                send_without_asking: true,
                without_asking_until: until,
                mentions_only: prior
                    .as_ref()
                    .is_some_and(|(setting, _)| setting.mentions_only),
            };
            queue_setting(
                tx,
                SettingRoute {
                    private: &private.id,
                    agent: &agent.key,
                    target: &hold.target_chat,
                },
                conversation,
                &value,
                now,
                prior.map(|(_, at)| at),
            )?;
            return Ok((Verdict::Sent, true));
        }
        Ok((Verdict::Sent, false))
    })?)
}

fn set_setting(
    session: &mut Session,
    agent_id: &str,
    target: &str,
    setting: &AgentChatSetting,
) -> Result<SetAgentSetting, Failure> {
    let conn = session.store.conn();
    let Some(room) = agents::by_id(conn, agent_id)?.and_then(|agent| agent.chat_id) else {
        return Ok(SetAgentSetting::NoSuchAgent);
    };
    let Some((private, agent, card)) =
        authority::load_room(session, &room)?.filter(|(_, agent, _)| agent.id == agent_id)
    else {
        return Ok(SetAgentSetting::NoSuchAgent);
    };
    let Some(conversation) = authority::local_target(conn, &card, Some(&private), target)? else {
        return Ok(SetAgentSetting::NotInCard);
    };
    session.store.tx(|tx| {
        let prior = agent_activity::setting_get(tx, &agent.key, target)?.map(|(_, at)| at);
        queue_setting(
            tx,
            SettingRoute {
                private: &private.id,
                agent: &agent.key,
                target,
            },
            conversation,
            setting,
            unix_millis(),
            prior,
        )
    })?;
    Ok(SetAgentSetting::Sent)
}

struct SettingRoute<'a> {
    private: &'a str,
    agent: &'a [u8; 32],
    target: &'a str,
}

fn queue_setting(
    conn: &Connection,
    route: SettingRoute<'_>,
    conversation: String,
    setting: &AgentChatSetting,
    now: u64,
    prior: Option<u64>,
) -> Result<(), StoreError> {
    let until = setting
        .without_asking_until
        .map(|seconds| utc_timestamp(seconds).ok_or(StoreError::Db))
        .transpose()?;
    let at = now.max(prior.unwrap_or(0) + 1);
    let wire = Envelope::new(
        new_id(),
        at,
        Body::AgentSetting {
            conversation,
            send_without_asking: setting.send_without_asking,
            without_asking_until: until,
            mentions_only: setting.mentions_only,
        },
    );
    agent_activity::setting_put(
        conn,
        SettingWrite {
            agent: route.agent,
            chat: route.target,
            setting,
            at,
            id: &wire.id,
        },
    )?;
    outbox::queue_control(conn, route.private, &wire, now / 1_000)
}
