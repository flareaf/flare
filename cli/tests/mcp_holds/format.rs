//! A formatted agent send is held like any other: the sponsor reviews its
//! literal source, and only approval delivers it (ARCHITECTURE.md §6;
//! docs/guidelines/agents.md A1; docs/guidelines/text.md T5;
//! docs/guidelines/envelopes.md E6).

use flare_core::outcome::{NeedsYou, TextMode, Verdict, WithoutAsking};
use flare_core::text::MAX_TEXT_BYTES;
use serde_json::json;

use crate::pair::{Grouped, ROLES, find_message, received_message};
use crate::pairing_fixture::cell;
use crate::process::{data, error_code};
use crate::{await_verdict, hold_id, text_hold};

#[tokio::test]
async fn held_format_keeps_source_and_approval() {
    let cell = cell();
    let (group, mut host, chat) = Grouped::start(&cell, ROLES).await;
    let text = "**Plan**: read [the brief](https://example.com/brief)";
    for refused in [
        json!(2),
        json!(0),
        json!("1"),
        json!(1.5),
        json!(true),
        json!(null),
    ] {
        let id = host.begin_tool(
            "message_send",
            json!({"conversation_id":chat,"text":text,"text_format":refused}),
        );
        assert_eq!(
            host.response(id).await["error"]["code"],
            -32602,
            "{refused}"
        );
    }
    // A formatted text is never cut: over the limit once cleaned, it is
    // refused before anything is held.
    let long = format!("{}\u{200B}", "a".repeat(MAX_TEXT_BYTES + 1));
    let over = host
        .tool(
            "message_send",
            json!({"conversation_id":chat,"text":long,"text_format":1}),
        )
        .await;
    assert_eq!(error_code(&over), "too_large");
    let sponsor = &group.pairing.sponsor.core;
    assert_eq!(sponsor.needs_you().await, NeedsYou::List { items: vec![] });

    let held = host
        .tool(
            "message_send",
            json!({"conversation_id":chat,"text":text,"text_format":1}),
        )
        .await;
    let send_id = hold_id(data(&held)).to_owned();
    // The sponsor sees exactly the source, drawn as text with no link to
    // follow; the format grants nothing past the hold.
    let approval = text_hold(&group, text, 0).await;
    assert!(
        find_message(&group.peer.core, &group.peer_group, text)
            .await
            .is_none()
    );
    assert_eq!(
        sponsor.approve_send(&approval, WithoutAsking::NotYet).await,
        Verdict::Sent
    );
    await_verdict(&mut host, &send_id, true).await;
    let message = received_message(&group.peer.core, &group.peer_group, text).await;
    assert_eq!(message.text_mode, TextMode::V1);
    assert!(message.sender.is_some_and(|sender| sender.agent.is_some()));
    assert_eq!(
        message
            .links
            .iter()
            .map(|link| link.target.destination.as_str())
            .collect::<Vec<_>>(),
        ["https://example.com/brief"]
    );
    host.finish().await;
}
