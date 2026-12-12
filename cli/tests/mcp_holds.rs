//! Sponsor approval through the real stdio host and cell (ARCHITECTURE.md §6;
//! docs/guidelines/agents.md A1–A5; docs/guidelines/envelopes.md E2, E4).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "mcp_holds/files.rs"]
mod files;
#[path = "mcp_holds/format.rs"]
mod format;
// Host paths exist only on unix hosts; elsewhere `--files` is refused at
// startup (`mcp::files` tests that).
#[cfg(unix)]
#[path = "mcp_holds/host_files.rs"]
mod host_files;
#[path = "mcp_stdio/pair.rs"]
mod pair;
#[path = "agent_pair/fixture.rs"]
#[allow(dead_code)]
mod pairing_fixture;
#[path = "mcp_stdio/process.rs"]
#[allow(dead_code)]
mod process;
mod support;

use flare_core::Draft;
use flare_core::outcome::{
    AgentChatSetting, AgentConsentOutcome, AnswerAsk, ChatAgents, GroupInfoResult, HeldContent,
    MemberKindOut, NeedsYou, NeedsYouItem, Send, SetAgentSetting, Verdict, WithoutAsking,
};
use serde_json::{Value, json};

use pair::{Grouped, ROLES, eventually, find_message, group_conversation, received_message};
use pairing_fixture::cell;
use process::{MCP, Mcp, data, private_chat};

async fn send_text(host: &mut Mcp, chat: &str, text: &str) -> Value {
    let result = host
        .tool("message_send", json!({"conversation_id":chat,"text":text}))
        .await;
    data(&result).clone()
}

fn hold_id(held: &Value) -> &str {
    assert_eq!(held["state"], "held");
    assert!(held["message_id"].is_null());
    held["send_id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .unwrap()
}

async fn sponsor_hold(group: &Grouped, expected: HeldContent) -> String {
    eventually(|| async {
        let NeedsYou::List { items } = group.pairing.sponsor.core.needs_you().await else {
            panic!("could not read sponsor approvals");
        };
        items.into_iter().find_map(|item| match item {
            NeedsYouItem::HeldSend {
                send_id,
                agent_id,
                chat_id,
                content,
                ..
            } if content == expected => {
                assert_eq!(agent_id, group.pairing.agent_id);
                assert_eq!(chat_id, group.sponsor_group);
                Some(send_id)
            }
            _ => None,
        })
    })
    .await
}

async fn text_hold(group: &Grouped, text: &str, links: u32) -> String {
    sponsor_hold(
        group,
        HeldContent::Text {
            body: text.into(),
            chars: text.chars().count().try_into().unwrap(),
            links,
        },
    )
    .await
}

async fn await_verdict(host: &mut Mcp, send_id: &str, sent: bool) {
    let room = private_chat(host).await;
    let page = host
        .tool("messages_wait", json!({"timeout_seconds":8}))
        .await;
    let [message] = data(&page)["messages"].as_array().unwrap().as_slice() else {
        panic!("expected only the sponsor's verdict");
    };
    assert_eq!(message["verdict"], json!({"send_id":send_id,"sent":sent}));
    assert_eq!(message["conversation_id"], room);
    assert_eq!(message["sender"]["kind"], "person");
}

#[tokio::test]
async fn a_group_send_waits_and_goes_on_send_even_after_restart() {
    let cell = cell();
    let (group, mut host, chat) = Grouped::start(&cell, ROLES).await;
    let text = "Read https://example.com/launch";
    let held = send_text(&mut host, &chat, text).await;
    let send_id = hold_id(&held);
    let approval = text_hold(&group, text, 1).await;
    assert!(
        find_message(&group.peer.core, &group.peer_group, text)
            .await
            .is_none()
    );
    assert!(!host.finish().await.contains(text));
    let mut host = Mcp::start(&group.pairing.terminal, MCP);
    private_chat(&mut host).await;
    assert_eq!(
        group
            .pairing
            .sponsor
            .core
            .approve_send(&approval, WithoutAsking::NotYet)
            .await,
        Verdict::Sent,
    );
    await_verdict(&mut host, send_id, true).await;
    let message = received_message(&group.peer.core, &group.peer_group, text).await;
    assert!(message.sender.unwrap().agent.is_some());
    assert_eq!(
        group.pairing.sponsor.core.decline_send(&approval).await,
        Verdict::Gone
    );
    assert!(!host.finish().await.contains(text));
}

#[tokio::test]
async fn dont_send_drops_it() {
    let cell = cell();
    let (group, mut host, chat) = Grouped::start(&cell, ROLES).await;
    let text = "Discard this";
    let held = send_text(&mut host, &chat, text).await;
    let approval = text_hold(&group, text, 0).await;
    let sponsor = &group.pairing.sponsor.core;
    assert_eq!(sponsor.decline_send(&approval).await, Verdict::Sent);
    await_verdict(&mut host, hold_id(&held), false).await;
    assert_eq!(
        sponsor.approve_send(&approval, WithoutAsking::NotYet).await,
        Verdict::Gone
    );
    // A later group message reaches the peer; the declined text did not.
    let marker = "Decision recorded";
    assert!(matches!(
        sponsor.send(&group.sponsor_group, marker.into()).await,
        Send::Queued { .. }
    ));
    received_message(&group.peer.core, &group.peer_group, marker).await;
    assert!(
        find_message(&group.peer.core, &group.peer_group, text)
            .await
            .is_none()
    );
    host.finish().await;
}

#[tokio::test]
async fn for_one_hour_sends_at_once_then_lapses() {
    let cell = cell();
    let (group, mut host, chat) = Grouped::start(&cell, ROLES).await;
    hold_id(&send_text(&mut host, &chat, "Review me first").await);
    let approval = text_hold(&group, "Review me first", 0).await;
    let sponsor = &group.pairing.sponsor.core;
    assert_eq!(
        sponsor
            .approve_send(&approval, WithoutAsking::OneHour)
            .await,
        Verdict::Sent
    );
    group_conversation(&mut host, |chat| chat["send_without_asking"] == true).await;
    host.finish().await;

    let mut host = Mcp::start(&group.pairing.terminal, MCP);
    group_conversation(&mut host, |chat| chat["send_without_asking"] == true).await;
    let direct = "No new approval needed";
    assert_eq!(send_text(&mut host, &chat, direct).await["state"], "sent");
    received_message(&group.peer.core, &group.peer_group, direct).await;
    let from_sponsor = "Group reminder";
    let Send::Queued { message } = sponsor
        .send(&group.sponsor_group, from_sponsor.into())
        .await
    else {
        panic!("could not send the group reminder");
    };
    let page = host
        .tool("messages_wait", json!({"timeout_seconds":8}))
        .await;
    assert!(
        data(&page)["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["message_id"] == message.id)
    );
    let reaction = json!({"conversation_id":chat,"message_id":message.id,"emoji":"👍"});
    assert_eq!(
        data(&host.tool("reaction_add", reaction.clone()).await)["state"],
        "sent"
    );
    assert_eq!(
        sponsor
            .set_agent_setting(
                &group.pairing.agent_id,
                &group.sponsor_group,
                AgentChatSetting {
                    send_without_asking: true,
                    without_asking_until: Some(1),
                    mentions_only: true,
                },
            )
            .await,
        SetAgentSetting::Sent,
    );
    let lapsed = group_conversation(&mut host, |chat| chat["mentions_only"] == true).await;
    assert_eq!(lapsed["send_without_asking"], false);
    assert_eq!(
        data(&host.tool("reaction_add", reaction).await),
        &json!({"state":"refused"})
    );
    let page = host
        .tool("messages_read", json!({"conversation_id":chat}))
        .await;
    assert!(
        !data(&page)["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["message_id"] == message.id)
    );
    hold_id(&send_text(&mut host, &chat, "Review again").await);
    text_hold(&group, "Review again", 0).await;
    host.finish().await;
}

#[tokio::test]
async fn the_one_to_one_never_waits() {
    let cell = cell();
    let pairing = pair::Paired::start(&cell).await;
    let mut host = Mcp::start(&pairing.terminal, MCP);
    let room = private_chat(&mut host).await;
    let sent = send_text(&mut host, &room, "Private check-in").await;
    assert_eq!(sent["state"], "sent");
    assert!(sent["send_id"].is_null());
    let sponsor = &pairing.sponsor.core;
    received_message(sponsor, &pairing.sponsor_chat, "Private check-in").await;
    assert_eq!(sponsor.needs_you().await, NeedsYou::List { items: vec![] });
    host.finish().await;
}

#[tokio::test]
async fn status_set_draws_working_without_a_hold() {
    let cell = cell();
    let (group, mut host, chat) = Grouped::start(&cell, ROLES).await;
    let sponsor = &group.pairing.sponsor.core;
    let result = host
        .tool("status_set", json!({"conversation_id":chat,"working":true}))
        .await;
    assert_eq!(data(&result), &json!({"state":"sent"}));
    eventually(|| async {
        let ChatAgents::List { agents } = sponsor.chat_agents(&group.sponsor_group).await else {
            return None;
        };
        agents.into_iter().find(|agent| {
            agent.working
                && agent.badge.agent_id.as_deref() == Some(group.pairing.agent_id.as_str())
        })
    })
    .await;
    assert_eq!(sponsor.needs_you().await, NeedsYou::List { items: vec![] });
    host.finish().await;
}

#[tokio::test]
async fn a_held_group_ask_keeps_its_id_when_answered() {
    let cell = cell();
    let (group, mut host, chat) = Grouped::start(&cell, ROLES).await;
    let question = "Is the release ready?";
    let result = host
        .tool(
            "ask",
            json!({"conversation_id":chat,"question":question,"options":["Yes","No"]}),
        )
        .await;
    let held = data(&result);
    let ask_id = held["ask_id"].as_str().filter(|id| !id.is_empty()).unwrap();
    let approval = sponsor_hold(
        &group,
        HeldContent::Ask {
            question: question.into(),
            options: vec!["Yes".into(), "No".into()],
        },
    )
    .await;
    let sponsor = &group.pairing.sponsor.core;
    assert_eq!(
        sponsor.approve_send(&approval, WithoutAsking::NotYet).await,
        Verdict::Sent
    );
    await_verdict(&mut host, hold_id(held), true).await;
    eventually(|| async {
        let NeedsYou::List { items } = group.peer.core.needs_you().await else { return None };
        items.into_iter().find(|item| matches!(item, NeedsYouItem::Ask { ask_id: id, chat_id, from_agent: true, question: text, .. } if id == ask_id && chat_id == &group.peer_group && text == question))
    }).await;
    let ChatAgents::List { agents } = group.peer.core.chat_agents(&group.peer_group).await else {
        panic!("the peer needs the admitted agent's opaque member id");
    };
    assert_eq!(
        group
            .peer
            .core
            .agent_consent(&group.peer_group, &agents[0].badge.member_id, true)
            .await,
        AgentConsentOutcome::Sent,
    );
    assert_eq!(
        group
            .peer
            .core
            .answer_ask(&group.peer_group, ask_id, 1)
            .await,
        AnswerAsk::Sent
    );
    let page = host
        .tool("messages_wait", json!({"timeout_seconds":8}))
        .await;
    let [message] = data(&page)["messages"].as_array().unwrap().as_slice() else {
        panic!("expected only the answer to the group ask");
    };
    assert_eq!(message["answer"], json!({"ask_id":ask_id,"option":"No"}));
    assert_eq!(message["conversation_id"], chat);
    host.finish().await;
}

#[tokio::test]
async fn mentions_only_passes_only_mentions() {
    let cell = cell();
    let (group, mut host, chat) = Grouped::start(&cell, ROLES).await;
    let sponsor = &group.pairing.sponsor.core;
    let peer = &group.peer.core;
    let agent = eventually(|| async {
        let GroupInfoResult::Ok { info } = peer.group_info(&group.peer_group).await else {
            return None;
        };
        info.members
            .into_iter()
            .find(|member| member.kind == MemberKindOut::Agent)
    })
    .await;
    assert_eq!(
        peer.agent_consent(&group.peer_group, &agent.id, true).await,
        AgentConsentOutcome::Sent
    );
    let setting = AgentChatSetting {
        send_without_asking: false,
        without_asking_until: None,
        mentions_only: true,
    };
    assert_eq!(
        sponsor
            .set_agent_setting(&group.pairing.agent_id, &group.sponsor_group, setting)
            .await,
        SetAgentSetting::Sent,
    );
    group_conversation(&mut host, |row| row["mentions_only"] == true).await;

    let plain = "lunch?";
    assert!(matches!(
        peer.send(&group.peer_group, Draft::from(plain)).await,
        Send::Queued { .. }
    ));
    received_message(sponsor, &group.sponsor_group, plain).await;
    let mention = "@Deploybot status?";
    let draft = Draft {
        mentions: vec![agent.id],
        ..Draft::from(mention)
    };
    let Send::Queued { message } = peer.send(&group.peer_group, draft).await else {
        panic!("could not queue the agent mention");
    };
    let page = host
        .tool("messages_wait", json!({"timeout_seconds":8}))
        .await;
    let [row] = data(&page)["messages"].as_array().unwrap().as_slice() else {
        panic!("the host must receive only the mention");
    };
    assert_eq!(row["message_id"], message.id);
    assert_eq!(row["conversation_id"], chat);
    assert_eq!(row["text"]["untrusted_text"], mention);
    assert_eq!(row["mentions_me"], true);
    host.finish().await;
}
