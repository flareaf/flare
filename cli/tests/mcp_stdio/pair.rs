//! Sponsor and host setup for stdio tool tests, reusing the real Task 27
//! pairing fixture (ARCHITECTURE.md §6; docs/guidelines/agents.md A5).

use std::time::Duration;

use flare_core::Core;
use flare_core::outcome::{
    Accept, AddAgent, Agents, ChatKind, Chats, Contacts, CreateGroup, DecidePairing, GroupChange,
    GroupSettings, InviteResult, Message, Messages, PairingDecision, PairingDetails, Roles, Scope,
};
use serde_json::{Value, json};
use tokio::time::{sleep, timeout};

use crate::pairing_fixture::{Host, Sponsor};
use crate::process::{MCP, Mcp, data, private_chat};
use crate::support::{Cell, Terminal};

pub const ROLES: Roles = Roles {
    read: true,
    send: true,
    react: true,
    ask: true,
    send_files: false,
};

pub struct Paired {
    pub sponsor: Sponsor,
    pub terminal: Terminal,
    pub agent_id: String,
    pub sponsor_chat: String,
}

impl Paired {
    pub async fn start(cell: &Cell) -> Self {
        Self::approve(cell, Sponsor::start(cell).await, ROLES, vec![]).await
    }

    pub async fn approve(cell: &Cell, sponsor: Sponsor, roles: Roles, chats: Vec<String>) -> Self {
        let terminal = Terminal::new(cell);
        let mut host = Host::start(
            &terminal,
            &[
                "agent",
                "pair",
                "--label",
                "Deploybot",
                "--ai",
                "Claude · Anthropic",
            ],
        );
        host.event("agent").await;
        let code = host.event("pairing_code").await;
        let id = sponsor.answer(code["code"].as_str().unwrap()).await;
        host.event("check_words").await;
        let PairingDetails::Ready { view } = sponsor.core.pairing_details(&id).await else {
            panic!("sponsor did not receive pairing details");
        };
        let DecidePairing::Approved { agent_id, .. } = sponsor
            .core
            .decide_pairing(
                &id,
                PairingDecision::Approve(Scope {
                    label: view.label,
                    ai: view.ai.unwrap(),
                    roles,
                    chats,
                    days: 7,
                }),
            )
            .await
        else {
            panic!("sponsor could not approve the pairing");
        };
        host.event("approved").await;
        host.event("joined").await;
        host.finish(0).await;
        let sponsor_chat = eventually(|| async {
            let Agents::List { agents } = sponsor.core.agents().await else {
                return None;
            };
            agents
                .into_iter()
                .find(|agent| agent.agent_id == agent_id)?
                .chat_id
        })
        .await;
        Self {
            sponsor,
            terminal,
            agent_id,
            sponsor_chat,
        }
    }
}

pub struct Grouped {
    pub pairing: Paired,
    pub sponsor_group: String,
    pub peer: Sponsor,
    pub peer_group: String,
}

impl Grouped {
    pub async fn start(cell: &Cell, roles: Roles) -> (Self, Mcp, String) {
        let sponsor = Sponsor::start(cell).await;
        let (sponsor_group, peer, peer_group) = group(cell, &sponsor.core).await;
        let pairing = Paired::approve(cell, sponsor, roles, vec![sponsor_group.clone()]).await;
        let mut host = Mcp::start(&pairing.terminal, MCP);
        private_chat(&mut host).await;
        assert!(matches!(
            pairing
                .sponsor
                .core
                .add_agent(&sponsor_group, &pairing.agent_id)
                .await,
            AddAgent::Added | AddAgent::Queued
        ));
        let chat = group_conversation(&mut host, |_| true).await;
        let host_group = chat["conversation_id"].as_str().unwrap().to_owned();
        (
            Self {
                pairing,
                sponsor_group,
                peer,
                peer_group,
            },
            host,
            host_group,
        )
    }
}

pub async fn group_conversation(mcp: &mut Mcp, predicate: impl Fn(&Value) -> bool) -> Value {
    timeout(Duration::from_secs(12), async {
        loop {
            let result = mcp.tool("conversations_list", json!({})).await;
            if let Some(group) =
                data(&result).as_array().unwrap().iter().find(|chat| {
                    chat["title"]["untrusted_text"] == "Launch crew" && predicate(chat)
                })
            {
                assert_eq!(group["with_sponsor"], false);
                return group.clone();
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("agent group or setting was not visible")
}

async fn group(cell: &Cell, sponsor: &Core) -> (String, Sponsor, String) {
    let peer = Sponsor::start(cell).await;
    let InviteResult::Ok { invite } = peer.core.invite(false).await else {
        panic!("peer could not make an invite");
    };
    assert!(matches!(
        sponsor.accept(&invite.link).await,
        Accept::Started { .. }
    ));
    let contact = eventually(|| async {
        let Contacts::Ok { contacts } = sponsor.contacts().await else {
            return None;
        };
        contacts
            .into_iter()
            .find(|contact| contact.reachable)
            .map(|contact| contact.id)
    })
    .await;
    let CreateGroup::Started { chat_id } =
        sponsor.create_group("Launch crew", &[contact], false).await
    else {
        panic!("sponsor could not create the group");
    };
    let peer_group = eventually(|| async {
        let Chats::Ok { chats } = peer.core.chats().await else {
            return None;
        };
        chats
            .into_iter()
            .find(|chat| chat.kind == ChatKind::Group && chat.people == 2)
            .map(|chat| chat.id)
    })
    .await;
    assert_eq!(
        sponsor
            .set_group_settings(
                &chat_id,
                GroupSettings {
                    agent_policy: Some(flare_core::outcome::AgentPolicy::Allow),
                    ..GroupSettings::default()
                },
            )
            .await,
        GroupChange::Done,
    );
    (chat_id, peer, peer_group)
}

pub async fn received_message(core: &Core, chat: &str, expected: &str) -> Message {
    eventually(|| async { find_message(core, chat, expected).await }).await
}

pub async fn find_message(core: &Core, chat: &str, expected: &str) -> Option<Message> {
    let Messages::Ok { messages, .. } = core.messages(chat, None, None).await else {
        panic!("test conversation is unavailable");
    };
    messages
        .into_iter()
        .find(|message| !message.mine && message.text == expected)
}

pub async fn eventually<T, F: Future<Output = Option<T>>>(mut probe: impl FnMut() -> F) -> T {
    timeout(Duration::from_secs(12), async {
        loop {
            if let Some(result) = probe().await {
                return result;
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("a real pairing or delivery did not settle")
}
