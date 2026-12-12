//! Documents over HTTP as over stdio: the same text windows and wrapper, and
//! `document_send` only with the files scope (ARCHITECTURE.md §6;
//! docs/guidelines/agents.md A1, A11, A12).

use flare_core::outcome::{Agents, SendLongForm, StoreDraft};
use flare_core::text::clean_text;
use serde_json::{Value, json};

use crate::fixture::{ALL_ROLES, Issuer, NAME, eventually, result};
use crate::pairing_fixture::Sponsor;
use crate::support::Cell;
use crate::wire::Client;

fn spec() -> String {
    let mut text = String::from("# Delivery spec\n\n");
    for line in 0..1_000 {
        text.push_str(&format!("Line {line} explains a rule.\n"));
    }
    text
}

#[tokio::test]
async fn http_reads_document_windows_and_needs_files_scope_to_send() {
    let cell = Cell::start_with(&[
        ("FLARE_MEDIA", "on"),
        ("FLARE_BLOB_MIN_FREE_BYTES", "1"),
        ("FLARE_BLOB_RETENTION", "keep"),
    ]);
    let sponsor = Sponsor::start(&cell).await;
    let issuer = Issuer::start(&cell).await;
    let client = Client::start(NAME).await;
    let (agent_id, code) = issuer.pair(&sponsor, &client, ALL_ROLES).await;
    let tokens = issuer.redeem(&client, &code).await;
    let token = tokens.access.as_str();

    // A read-only-for-files grant may not send a document at all.
    let refused = issuer
        .tool(
            token,
            "document_send",
            json!({"conversation_id":"c","text":"hi"}),
        )
        .await;
    assert_eq!(refused.status, 403);
    assert!(refused.body.contains("insufficient_scope"));

    // The sponsor writes a long form into the agent's room.
    let room = eventually(|| async {
        let Agents::List { agents } = sponsor.core.agents().await else {
            return None;
        };
        agents
            .into_iter()
            .find(|agent| agent.agent_id == agent_id)?
            .chat_id
    })
    .await;
    sponsor.core.server_info().await;
    let text = spec();
    let StoreDraft::Ok { revision } = sponsor
        .core
        .store_draft(&room, 0, &text, None, &[], None)
        .await
    else {
        panic!("the draft was not stored");
    };
    let SendLongForm::Queued { message, .. } = sponsor.core.send_long_form(&room, revision).await
    else {
        panic!("the long form was not queued");
    };
    let chat = eventually(|| async {
        let listed = result(&issuer.tool(token, "conversations_list", json!({})).await);
        listed["structuredContent"]
            .as_array()?
            .iter()
            .find(|chat| chat["with_sponsor"] == true)
            .map(|chat| {
                chat["conversation_id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned()
            })
    })
    .await;
    let entry = eventually(|| async {
        let page = result(
            &issuer
                .tool(
                    token,
                    "messages_read",
                    json!({"conversation_id":chat,"limit":100}),
                )
                .await,
        );
        page["structuredContent"]["messages"]
            .as_array()?
            .iter()
            .find(|entry| entry["message_id"] == message.id)
            .cloned()
    })
    .await;
    assert_eq!(entry["long_form"]["read_with"], "attachment_get");
    let mut args =
        json!({"conversation_id":chat,"message_id":message.id,"index":0,"max_bytes":8192});
    let mut whole = String::new();
    loop {
        let read: Value = result(&issuer.tool(token, "attachment_get", args.clone()).await);
        let read = &read["structuredContent"];
        assert_eq!(read["author"]["kind"], "person");
        whole.push_str(read["text"]["untrusted_text"].as_str().unwrap());
        match read["text"]["next_offset"].as_u64() {
            Some(next) => args["offset"] = json!(next),
            None => break,
        }
    }
    assert_eq!(whole, clean_text(&text));
}
