//! Held files stay private until approval (ARCHITECTURE.md §6;
//! docs/guidelines/agents.md A1; docs/guidelines/delivery.md D11–D13).

use flare_core::outcome::{FileLine, HeldContent, Verdict, WithoutAsking};
use serde_json::{Value, json};

use crate::pair::{Grouped, Paired, ROLES, find_message, received_message};
use crate::pairing_fixture::{Sponsor, cell};
use crate::process::{MCP, Mcp, data, error_code, private_chat};
use crate::support::Cell;
use crate::{hold_id, sponsor_hold};

const NAME: &str = "launch-notes.txt";
const TYPE: &str = "text/plain";
const CAPTION: &str = "Notes for launch";
const ENCODED: &str = "TGlmdG9mZiE=";

fn file_args(chat: &str) -> Value {
    json!({"conversation_id":chat,"name":NAME,"media_type":TYPE,"data":ENCODED})
}

#[tokio::test]
async fn attachment_send_refuses_when_the_cell_has_no_media() {
    let cell = cell();
    let pairing = Paired::approve(
        &cell,
        Sponsor::start(&cell).await,
        flare_core::outcome::Roles {
            send_files: true,
            ..ROLES
        },
        vec![],
    )
    .await;
    let mut host = Mcp::start(&pairing.terminal, MCP);
    let room = private_chat(&mut host).await;
    let response = host.tool("attachment_send", file_args(&room)).await;
    assert_eq!(data(&response), &json!({"state":"refused"}));
    host.finish().await;
}

#[tokio::test]
async fn attachment_send_needs_the_role_and_delivers_the_approved_file() {
    let cell = Cell::start_with(&[
        ("FLARE_MEDIA", "on"),
        ("FLARE_BLOB_MIN_FREE_BYTES", "1"),
        ("FLARE_BLOB_RETENTION", "keep"),
    ]);
    let pairing = Paired::start(&cell).await;
    let mut denied = Mcp::start(&pairing.terminal, MCP);
    let room = private_chat(&mut denied).await;
    assert_eq!(
        error_code(&denied.tool("attachment_send", file_args(&room)).await),
        "not_allowed"
    );
    denied.finish().await;
    let (group, mut host, chat) = Grouped::start(
        &cell,
        flare_core::outcome::Roles {
            send_files: true,
            ..ROLES
        },
    )
    .await;
    let mut args = file_args(&chat);
    args["caption"] = json!(CAPTION);
    let result = host.tool("attachment_send", args).await;
    let send_id = hold_id(data(&result));
    let approval = sponsor_hold(
        &group,
        HeldContent::Media {
            files: vec![FileLine {
                name: NAME.into(),
                media_type: TYPE.into(),
                size: 8,
            }],
            caption: Some(CAPTION.into()),
        },
    )
    .await;
    assert!(
        find_message(&group.peer.core, &group.peer_group, CAPTION)
            .await
            .is_none()
    );
    let log = host.finish().await;
    assert!(!log.contains(NAME) && !log.contains(CAPTION) && !log.contains(ENCODED));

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
    let page = host
        .tool("messages_wait", json!({"timeout_seconds":8}))
        .await;
    let receipt = data(&page)["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["verdict"]["send_id"] == send_id)
        .unwrap();
    assert_eq!(receipt["verdict"], json!({"send_id":send_id,"sent":true}));
    assert_eq!(receipt["conversation_id"], chat);
    assert_eq!(receipt["sender"]["kind"], "agent");
    let message = received_message(&group.peer.core, &group.peer_group, CAPTION).await;
    assert!(message.sender.unwrap().agent.is_some());
    let history = host
        .tool("messages_read", json!({"conversation_id":chat}))
        .await;
    let entry = data(&history)["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["message_id"] == message.id)
        .unwrap();
    let info =
        json!({"index":0,"name":{"untrusted_text":NAME},"media_type":TYPE,"size":8,"kind":"text"});
    assert_eq!(entry["attachments"], json!([info]));
    let args = json!({"conversation_id":chat,"message_id":message.id,"index":0});
    // Text by default, wrapped with its author; the bytes only on request.
    let read = data(&host.tool("attachment_get", args.clone()).await).clone();
    assert_eq!(read["info"], info);
    assert_eq!(read["author"]["kind"], "agent");
    assert_eq!(
        read["text"],
        json!({"state":"text","untrusted_text":"Liftoff!","offset":0,"next_offset":null,
               "total_bytes":8,"truncated":false})
    );
    let mut bytes = args.clone();
    bytes["bytes"] = json!(true);
    let raw = data(&host.tool("attachment_get", bytes).await).clone();
    assert_eq!(
        raw,
        json!({"conversation_id":chat,"message_id":message.id,"author":read["author"],
               "info":info,"data":ENCODED})
    );
    let mut other_room = args;
    other_room["conversation_id"] = json!(private_chat(&mut host).await);
    assert_eq!(
        error_code(&host.tool("attachment_get", other_room).await),
        "no_such_message"
    );
    let log = host.finish().await;
    assert!(!log.contains(NAME) && !log.contains(CAPTION) && !log.contains(ENCODED));
}
