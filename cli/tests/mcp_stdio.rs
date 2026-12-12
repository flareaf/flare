//! Agent tools through the real CLI and a local ciphertext-only cell
//! (ARCHITECTURE.md §6; docs/guidelines/agents.md A1, A4).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "mcp_stdio/pair.rs"]
mod pair;
#[path = "agent_pair/fixture.rs"]
#[allow(dead_code)]
mod pairing_fixture;
#[path = "mcp_stdio/process.rs"]
mod process;
#[path = "mcp_stdio/scope.rs"]
mod scope;
mod support;
#[path = "mcp_stdio/transport.rs"]
mod transport;

use flare_core::outcome::{AnswerAsk, Messages, NeedsYou, NeedsYouItem, Send};
use serde_json::json;

use pair::{Paired, eventually, received_message};
use pairing_fixture::cell;
use process::{MCP, Mcp, data, private_chat};

#[tokio::test]
async fn a_sponsors_message_wakes_messages_wait_wrapped_and_read_pages_forward() {
    let cell = cell();
    let pairing = Paired::start(&cell).await;
    let mut host = Mcp::start(&pairing.terminal, MCP);
    let chat = private_chat(&mut host).await;
    assert!(matches!(
        pairing
            .sponsor
            .core
            .send(&pairing.sponsor_chat, "Before restart".into())
            .await,
        Send::Queued { .. }
    ));
    let prior = host.tool("messages_wait", json!({})).await;
    assert_eq!(
        data(&prior)["messages"][0]["text"]["untrusted_text"],
        "Before restart"
    );
    host.finish().await;

    let mut host = Mcp::start(&pairing.terminal, MCP);
    private_chat(&mut host).await;
    let waiting = host.begin_tool("messages_wait", json!({"timeout_seconds":8}));
    assert_eq!(host.rpc("ping", json!({})).await["result"], json!({}));
    assert!(matches!(
        pairing
            .sponsor
            .core
            .send(&pairing.sponsor_chat, "Deploy?".into())
            .await,
        Send::Queued { .. }
    ));
    let wrapped = host.tool_response(waiting).await;
    let [message] = data(&wrapped)["messages"].as_array().unwrap().as_slice() else {
        panic!("a restarted host must receive only the new message");
    };
    assert_eq!(message["text"], json!({"untrusted_text":"Deploy?"}));
    assert_eq!(message["sender"]["kind"], "person");
    assert_eq!(
        message["sender"]["name"],
        json!({"untrusted_text":"Jordan"})
    );
    assert_eq!(message["conversation_id"], chat);
    assert!(message["sent_at"].as_str().unwrap().ends_with('Z'));
    let first = host
        .tool("messages_read", json!({"conversation_id":chat,"limit":1}))
        .await;
    let first = data(&first);
    assert_eq!(
        first["messages"][0]["text"]["untrusted_text"],
        "Before restart"
    );
    let second = host
        .tool(
            "messages_read",
            json!({"conversation_id":chat,"limit":1,"since":first["cursor"]}),
        )
        .await;
    assert!(
        data(&second)["messages"][0] == *message,
        "paged message disagrees with the wait"
    );
    let empty = host
        .tool("messages_wait", json!({"timeout_seconds":1}))
        .await;
    assert_eq!(data(&empty)["messages"], json!([]));
    let after = host
        .tool(
            "messages_read",
            json!({"conversation_id":chat,"since":data(&wrapped)["cursor"]}),
        )
        .await;
    assert_eq!(data(&after)["messages"], json!([]));
    let log = host.finish().await;
    assert!(!log.contains("Deploy?") && !log.contains("Jordan") && !log.contains(&chat));
}

#[tokio::test]
async fn send_react_and_ask_in_the_one_to_one() {
    let cell = cell();
    let pairing = Paired::start(&cell).await;
    let mut host = Mcp::start(&pairing.terminal, MCP);
    let chat = private_chat(&mut host).await;
    let sent = host
        .tool(
            "message_send",
            json!({"conversation_id":chat,"text":"Ready to ship"}),
        )
        .await;
    let sent = data(&sent);
    assert_eq!(sent["state"], "sent");
    received_message(
        &pairing.sponsor.core,
        &pairing.sponsor_chat,
        "Ready to ship",
    )
    .await;
    let reacted = host
        .tool(
            "reaction_add",
            json!({"conversation_id":chat,"message_id":sent["message_id"],"emoji":"🟢"}),
        )
        .await;
    assert_eq!(data(&reacted)["state"], "sent");
    eventually(|| async {
        let Messages::Ok { messages, .. } = pairing
            .sponsor
            .core
            .messages(&pairing.sponsor_chat, None, None)
            .await
        else {
            return None;
        };
        messages
            .iter()
            .any(|message| {
                message.id == sent["message_id"].as_str().unwrap()
                    && message.reactions.iter().any(|reaction| {
                        reaction.emoji == "🟢" && reaction.count == 1 && !reaction.mine
                    })
            })
            .then_some(())
    })
    .await;
    let ask = host
        .tool(
            "ask",
            json!({"conversation_id":chat,"question":"Ship it?","options":["Yes","No"]}),
        )
        .await;
    let ask = data(&ask);
    assert_eq!(ask["state"], "sent");
    let id = ask["ask_id"].as_str().unwrap();
    eventually(|| async {
        let NeedsYou::List { items } = pairing.sponsor.core.needs_you().await else { return None };
        items.into_iter().find(|item| matches!(item, NeedsYouItem::Ask { ask_id, from_agent: true, question, .. } if ask_id == id && question == "Ship it?"))
    }).await;
    assert_eq!(
        pairing
            .sponsor
            .core
            .answer_ask(&pairing.sponsor_chat, id, 0)
            .await,
        AnswerAsk::Sent
    );
    let answer = host
        .tool("messages_wait", json!({"timeout_seconds":8}))
        .await;
    let [message] = data(&answer)["messages"].as_array().unwrap().as_slice() else {
        panic!("only the sponsor's answer should wake the host");
    };
    assert_eq!(message["answer"], json!({"ask_id":id,"option":"Yes"}));
    assert_eq!(message["sender"]["kind"], "person");
    let history = host
        .tool("messages_read", json!({"conversation_id":chat}))
        .await;
    let agent = data(&history)["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["message_id"] == sent["message_id"])
        .unwrap();
    assert_eq!(agent["sender"]["kind"], "agent");
    assert_eq!(
        agent["sender"]["sponsor"],
        json!({"untrusted_text":"Jordan"})
    );
    host.finish().await;
}
