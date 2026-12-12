//! An agent sends long form on a person's path: the same excerpt, marker
//! and one file, held whole for its sponsor; short text goes as format v1
//! (docs/guidelines/agents.md A1, A11, A12; docs/guidelines/envelopes.md
//! E10; docs/guidelines/text.md T5, T6).

use flare_core::Core;
use flare_core::outcome::{
    DocumentOpen, DownloadAttachment, FileLine, HeldContent, Messages, NeedsYou, NeedsYouItem,
    Roles, TextFormat, Verdict, WithoutAsking,
};
use flare_core::text::clean_text;
use serde_json::{Value, json};

use crate::fixtures::{excerpt, spec};
use crate::media_cell;
use crate::pair::{Grouped, Paired, ROLES, eventually};
use crate::pairing_fixture::{Sponsor, cell};
use crate::process::{MCP, Mcp, data, error_code, private_chat};

const FILES: Roles = Roles {
    send_files: true,
    ..ROLES
};
const SHORT: &str = "# Plan\n\nShip **Friday**.";

fn send(chat: &str, text: &str) -> Value {
    json!({"conversation_id":chat,"text":text})
}

async fn paired(cell: &crate::support::Cell) -> (Paired, Mcp, String) {
    let pairing = Paired::approve(cell, Sponsor::start(cell).await, FILES, vec![]).await;
    let mut host = Mcp::start(&pairing.terminal, MCP);
    let room = private_chat(&mut host).await;
    (pairing, host, room)
}

/// A message `core` received in `chat` whose text is `text`.
async fn received(core: &Core, chat: &str, text: &str) -> flare_core::outcome::Message {
    eventually(|| async {
        let Messages::Ok { messages, .. } = core.messages(chat, None, None).await else {
            return None;
        };
        messages
            .into_iter()
            .find(|message| !message.mine && message.text == text)
    })
    .await
}

/// The plaintext `core` holds once it downloads `message`'s file.
async fn plain(core: &Core, chat: &str, message: &str) -> Vec<u8> {
    core.server_info().await;
    assert!(matches!(
        core.download_attachment(chat, message, 0).await,
        DownloadAttachment::Queued | DownloadAttachment::Cached
    ));
    let source = eventually(|| async { core.media_source(chat, message, 0).await }).await;
    let mut bytes = Vec::new();
    source.copy_plain(&mut bytes).unwrap();
    bytes
}

#[tokio::test]
async fn document_send_needs_the_files_role_even_for_text() {
    let cell = cell();
    let pairing = Paired::approve(&cell, Sponsor::start(&cell).await, ROLES, vec![]).await;
    let mut host = Mcp::start(&pairing.terminal, MCP);
    let room = private_chat(&mut host).await;
    assert_eq!(
        error_code(&host.tool("document_send", send(&room, SHORT)).await),
        "not_allowed"
    );
    assert!(
        crate::pair::find_message(&pairing.sponsor.core, &pairing.sponsor_chat, SHORT)
            .await
            .is_none()
    );
    host.finish().await;
}

#[tokio::test]
async fn document_send_holds_review_copy_then_delivers_long_form() {
    let cell = media_cell();
    let (group, mut host, chat) = Grouped::start(&cell, FILES).await;
    // A heading of exactly 64 characters: the file is that title plus
    // `.md`, the same name on the hold, the review copy and the recipient.
    let title = "Delivery spec for the postman who never reads the post, chapters";
    assert_eq!(title.chars().count(), 64);
    let text = spec().replacen("# Delivery spec", &format!("# {title}"), 1);
    let name = format!("{title}.md");
    assert!(matches!(
        flare_core::document::long_form_view(&text),
        flare_core::outcome::LongFormView::Ok { name: ref made, .. } if *made == name
    ));
    let opening = excerpt(&text);
    let source = clean_text(&text);
    let held = data(&host.tool("document_send", send(&chat, &text)).await).clone();
    assert_eq!(held["state"], "held");
    assert_eq!(held["sent_as"], "long_form");
    let send_id = held["send_id"].as_str().unwrap().to_owned();
    // The sponsor is asked about the exact file, which reached them whole.
    let expected = HeldContent::Media {
        files: vec![FileLine {
            name: name.clone(),
            media_type: "text/markdown".into(),
            size: source.len() as u64,
        }],
        caption: Some(opening.clone()),
    };
    let sponsor = &group.pairing.sponsor.core;
    let approval = eventually(|| async {
        let NeedsYou::List { items } = sponsor.needs_you().await else {
            return None;
        };
        items.into_iter().find_map(|item| match item {
            NeedsYouItem::HeldSend {
                send_id,
                content,
                review: Some(review),
                ..
            } if content == expected => Some((send_id, review)),
            _ => None,
        })
    })
    .await;
    let (approval, review) = approval;
    // The sponsor opens the exact file, in the reader, before deciding.
    assert_eq!(
        plain(sponsor, &review.chat_id, &review.message_id).await,
        source.as_bytes()
    );
    assert!(matches!(
        sponsor
            .document_open(&review.chat_id, &review.message_id, 0)
            .await,
        DocumentOpen::Ok { .. }
    ));
    assert!(
        crate::pair::find_message(&group.peer.core, &group.peer_group, &opening)
            .await
            .is_none()
    );
    assert_eq!(
        sponsor.approve_send(&approval, WithoutAsking::NotYet).await,
        Verdict::Sent
    );
    let message = received(&group.peer.core, &group.peer_group, &opening).await;
    assert!(message.sender.unwrap().agent.is_some());
    assert_eq!(message.text_format, Some(TextFormat::V1));
    let [file] = message.attachments.as_slice() else {
        panic!("one file");
    };
    assert_eq!(file.media_type, "text/markdown");
    assert_eq!(file.name.as_deref(), Some(name.as_str()));
    assert!(
        file.document
            .as_ref()
            .is_some_and(|document| document.long_form)
    );
    assert_eq!(
        plain(&group.peer.core, &group.peer_group, &message.id).await,
        source.as_bytes()
    );
    crate::fixtures::read_entry(&mut host, &chat, &message.id).await;
    let read = host
        .tool(
            "attachment_get",
            crate::fixtures::get(&chat, &message.id, 0),
        )
        .await;
    assert_eq!(data(&read)["info"]["name"]["untrusted_text"], name);
    assert!(!send_id.is_empty());
    let log = host.finish().await;
    assert!(!log.contains("Delivery spec") && !log.contains("postman"));
}

#[tokio::test]
async fn document_send_short_is_format_text_and_long_on_media_off_is_refused() {
    let cell = cell();
    let (pairing, mut host, room) = paired(&cell).await;
    let short = data(&host.tool("document_send", send(&room, SHORT)).await).clone();
    assert_eq!(short["state"], "sent");
    assert_eq!(short["sent_as"], "text");
    let message = received(&pairing.sponsor.core, &pairing.sponsor_chat, SHORT).await;
    assert_eq!(message.text_format, Some(TextFormat::V1));
    assert!(message.attachments.is_empty());
    let long = data(&host.tool("document_send", send(&room, &spec())).await).clone();
    assert_eq!(long, json!({"state":"refused","sent_as":"long_form"}));
    let log = host.finish().await;
    assert!(!log.contains("Friday") && !log.contains("postman"));
}

#[tokio::test]
async fn document_send_over_cap_is_too_large() {
    let cell = cell();
    let (_pairing, mut host, room) = paired(&cell).await;
    let huge = "word ".repeat(220_000);
    let refused = host.tool("document_send", send(&room, &huge)).await;
    assert_eq!(error_code(&refused), "too_large");
    assert_eq!(refused["structuredContent"]["max_bytes"], 1_048_576);
    // Nothing but hidden characters is no document.
    let empty = host
        .rpc(
            "tools/call",
            json!({"name":"document_send","arguments":send(&room, "\u{200B}\n")}),
        )
        .await;
    assert_eq!(empty["error"]["code"], -32602);
    let both = json!({"conversation_id":room,"text":SHORT,"path":"a.md"});
    let fault = host
        .rpc(
            "tools/call",
            json!({"name":"document_send","arguments":both}),
        )
        .await;
    assert_eq!(fault["error"]["code"], -32602);
    host.finish().await;
}

#[cfg(unix)]
#[tokio::test]
async fn document_send_path_needs_files_root() {
    let cell = cell();
    let (pairing, mut host, room) = paired(&cell).await;
    let by_path = json!({"conversation_id":room,"path":"plan.md"});
    assert_eq!(
        error_code(&host.tool("document_send", by_path.clone()).await),
        "files_off"
    );
    host.finish().await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("plan.md"), SHORT).unwrap();
    let mut args = MCP.to_vec();
    args.extend(["--files", dir.path().to_str().unwrap()]);
    let mut host = Mcp::start(&pairing.terminal, &args);
    private_chat(&mut host).await;
    let sent = data(&host.tool("document_send", by_path).await).clone();
    assert_eq!(sent["sent_as"], "text");
    received(&pairing.sponsor.core, &pairing.sponsor_chat, SHORT).await;
    let outside = json!({"conversation_id":room,"path":"../plan.md"});
    assert_eq!(
        error_code(&host.tool("document_send", outside).await),
        "file_refused"
    );
    let log = host.finish().await;
    assert!(!log.contains("plan.md") && !log.contains("Friday"));
}

#[cfg(unix)]
#[tokio::test]
async fn media_off_path_checks_send_permission_before_opening_any_file() {
    let cell = cell();
    let roles = Roles {
        send: false,
        send_files: true,
        ..ROLES
    };
    let pairing = Paired::approve(&cell, Sponsor::start(&cell).await, roles, vec![]).await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("present.md"), SHORT).unwrap();
    let mut args = MCP.to_vec();
    args.extend(["--files", dir.path().to_str().unwrap()]);
    let mut host = Mcp::start(&pairing.terminal, &args);
    let room = private_chat(&mut host).await;
    for path in ["present.md", "missing.md"] {
        let result = host
            .tool(
                "document_send",
                json!({
                    "conversation_id":room, "path":path
                }),
            )
            .await;
        assert_eq!(error_code(&result), "not_allowed", "{path}");
    }
    let log = host.finish().await;
    assert!(!log.contains("present.md") && !log.contains("missing.md"));
}
