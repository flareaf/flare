//! Agent tool scope and revocation through stdio on a real cell
//! (ARCHITECTURE.md §6; docs/guidelines/agents.md A1, A4).

use std::time::Duration;

use flare_core::outcome::{
    AgentConsentOutcome, ChatAgents, HeldContent, Messages, NeedsYou, NeedsYouItem, RevokeAgent,
    Roles, Send, SystemLine, Verdict, WithoutAsking,
};
use serde_json::json;
use tokio::time::{sleep, timeout};

use crate::pair::{Grouped, Paired, ROLES, eventually, find_message, received_message};
use crate::pairing_fixture::{Sponsor, cell};
use crate::process::{Mcp, data, error_code};

use super::{MCP, private_chat};

#[tokio::test]
async fn a_role_the_card_lacks_is_not_allowed() {
    let cell = cell();
    let pairing = Paired::approve(
        &cell,
        Sponsor::start(&cell).await,
        Roles {
            react: false,
            ..ROLES
        },
        vec![],
    )
    .await;
    let mut host = Mcp::start(&pairing.terminal, MCP);
    let chat = private_chat(&mut host).await;
    let sent = host
        .tool(
            "message_send",
            json!({"conversation_id":chat,"text":"No reactions"}),
        )
        .await;
    let denied = host
        .tool(
            "reaction_add",
            json!({"conversation_id":chat,"message_id":data(&sent)["message_id"],"emoji":"👍"}),
        )
        .await;
    assert_eq!(error_code(&denied), "not_allowed");
    host.finish().await;
}

#[tokio::test]
async fn group_sends_are_held_without_ending_the_agent() {
    let cell = cell();
    let (group, mut host, chat) = Grouped::start(&cell, ROLES).await;
    assert_ne!(group.sponsor_group, group.pairing.sponsor_chat);
    for (name, args) in [
        (
            "message_send",
            json!({"conversation_id":chat,"text":"Never sent"}),
        ),
        (
            "ask",
            json!({"conversation_id":chat,"question":"Never sent?","options":["Yes","No"]}),
        ),
    ] {
        let result = host.tool(name, args).await;
        let held = data(&result);
        assert_eq!(held["state"], "held");
        assert!(held["send_id"].as_str().is_some_and(|id| !id.is_empty()));
        if name == "ask" {
            assert!(held["ask_id"].as_str().is_some_and(|id| !id.is_empty()));
        }
    }
    assert!(
        find_message(&group.peer.core, &group.peer_group, "Never sent")
            .await
            .is_none()
    );
    let private = private_chat(&mut host).await;
    let sent = host
        .tool(
            "message_send",
            json!({"conversation_id":private,"text":"Still here"}),
        )
        .await;
    assert_eq!(data(&sent)["state"], "sent");
    host.finish().await;
}

#[tokio::test]
async fn a_group_mcp_agent_reads_answers_and_loses_access_on_one_revoke() {
    const FIRST: &str = "ring four group question copper shoreline";
    const ANSWER: &str = "ring four agent answer coral ridge";
    const AFTER: &str = "ring four private after revoke violet field";
    let cell = cell();
    let (group, mut host, chat) = Grouped::start(&cell, ROLES).await;
    let sponsor = &group.pairing.sponsor.core;
    let peer = &group.peer.core;
    let member = eventually(|| async {
        let ChatAgents::List { agents } = peer.chat_agents(&group.peer_group).await else {
            return None;
        };
        agents
            .into_iter()
            .find(|agent| agent.present && agent.badge.label == "Deploybot")
            .map(|agent| agent.badge.member_id)
    })
    .await;
    assert_eq!(
        peer.agent_consent(&group.peer_group, &member, true).await,
        AgentConsentOutcome::Sent
    );
    assert!(matches!(
        peer.send(&group.peer_group, FIRST.into()).await,
        Send::Queued { .. }
    ));
    timeout(Duration::from_secs(12), async {
        loop {
            let read = host
                .tool("messages_read", json!({"conversation_id":chat}))
                .await;
            if data(&read)["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["text"]["untrusted_text"] == FIRST)
            {
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the authorized agent sees the group message");
    let reply = host
        .tool(
            "message_send",
            json!({"conversation_id":chat,"text":ANSWER}),
        )
        .await;
    assert_eq!(data(&reply)["state"], "held");
    let approved = eventually(|| async {
        let NeedsYou::List { items } = sponsor.needs_you().await else {
            return None;
        };
        items.into_iter().find_map(|item| match item {
            NeedsYouItem::HeldSend {
                send_id,
                chat_id,
                agent_id,
                content: HeldContent::Text { body, .. },
                ..
            } if chat_id == group.sponsor_group
                && agent_id == group.pairing.agent_id
                && body == ANSWER =>
            {
                Some(send_id)
            }
            _ => None,
        })
    })
    .await;
    assert_eq!(
        sponsor.approve_send(&approved, WithoutAsking::NotYet).await,
        Verdict::Sent
    );
    let answer = received_message(peer, &group.peer_group, ANSWER).await;
    assert!(answer.sender.and_then(|sender| sender.agent).is_some());

    revoke(&group.pairing).await;
    eventually(|| async {
        let Messages::Ok { messages, .. } = peer.messages(&group.peer_group, None, None).await
        else {
            return None;
        };
        messages
            .iter()
            .any(|message| match message.system.as_deref() {
                Some(SystemLine::AgentRemoved { agent, .. }) => {
                    agent.name.as_deref() == Some("Deploybot")
                }
                _ => false,
            })
            .then_some(())
    })
    .await;
    assert!(matches!(
        peer.send(&group.peer_group, AFTER.into()).await,
        Send::Queued { .. }
    ));
    received_message(sponsor, &group.sponsor_group, AFTER).await;
    let denied = host
        .tool("messages_read", json!({"conversation_id":chat}))
        .await;
    assert_eq!(error_code(&denied), "revoked");
    let denied = host
        .tool(
            "message_send",
            json!({"conversation_id":chat,"text":"ring four forbidden reply"}),
        )
        .await;
    assert_eq!(error_code(&denied), "revoked");
    host.finish().await;
    cell.assert_never_logged(&[FIRST, ANSWER, AFTER, "Launch crew", "Deploybot", "Jordan"]);
}

#[tokio::test]
async fn after_revoke_every_tool_says_revoked() {
    let cell = cell();
    let pairing = Paired::start(&cell).await;
    let mut host = Mcp::start(&pairing.terminal, MCP);
    let chat = private_chat(&mut host).await;
    revoke(&pairing).await;
    timeout(Duration::from_secs(12), async {
        loop {
            let response = host.tool("conversations_list", json!({})).await;
            if response["structuredContent"]["error"] == "revoked" {
                assert!(response["isError"] == true);
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the running host did not verify revocation");
    for (name, args) in [
        ("messages_read", json!({"conversation_id":chat})),
        ("messages_wait", json!({})),
        (
            "message_send",
            json!({"conversation_id":chat,"text":"Not sent"}),
        ),
        (
            "reaction_add",
            json!({"conversation_id":chat,"message_id":"missing","emoji":"👍"}),
        ),
        (
            "ask",
            json!({"conversation_id":chat,"question":"Not sent?","options":["Yes","No"]}),
        ),
        (
            "attachment_get",
            json!({"conversation_id":chat,"message_id":"missing","index":0}),
        ),
        (
            "attachment_send",
            json!({"conversation_id":chat,"name":"a.txt","media_type":"text/plain","data":"YQ=="}),
        ),
        (
            "document_send",
            json!({"conversation_id":chat,"text":"Not sent"}),
        ),
        ("status_set", json!({"conversation_id":chat,"working":true})),
    ] {
        assert_eq!(error_code(&host.tool(name, args).await), "revoked");
    }
    host.finish().await;
}

#[tokio::test]
async fn a_host_started_after_revoke_answers_revoked_first() {
    let cell = cell();
    let pairing = Paired::start(&cell).await;
    revoke(&pairing).await;
    let mut host = Mcp::start(&pairing.terminal, MCP);
    assert_eq!(
        error_code(&host.tool("conversations_list", json!({})).await),
        "revoked"
    );
    host.finish().await;
}

async fn revoke(pairing: &Paired) {
    assert!(matches!(
        pairing.sponsor.core.revoke_agent(&pairing.agent_id).await,
        RevokeAgent::Revoked { .. }
    ));
}
