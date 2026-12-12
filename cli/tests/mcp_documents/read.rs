//! An agent reads every kind a member sends as wrapped text or facts
//! (docs/guidelines/agents.md A1, A4, A12; docs/guidelines/text.md T2, T7).

use flare_core::outcome::{AgentChatSetting, RevokeAgent, SetAgentSetting, SetTimer};
use flare_core::text::clean_text;
use serde_json::json;

use crate::fixtures::{
    DESCRIPTION, File, INVISIBLE_PAGE, PDF_PAGES, TITLE, encrypted_pdf, excerpt, get,
    malformed_pdf, markdown_bomb, only_wrapped, peer_allows_agent, read_entry, report_pdf,
    send_file, send_long_form, spec, whole_text,
};
use crate::media_cell;
use crate::pair::{Grouped, ROLES};
use crate::process::{Mcp, data, error_code};
use crate::word::{DOCX_ORDER, broken_docx, docx, docx_bomb};

#[tokio::test]
async fn long_form_reads_as_excerpt_then_whole_source_wrapped() {
    let cell = media_cell();
    let (group, mut host, chat) = Grouped::start(&cell, ROLES).await;
    peer_allows_agent(&group).await;
    let text = spec();
    let id = send_long_form(&group.peer.core, &group.peer_group, &text).await;
    let entry = read_entry(&mut host, &chat, &id).await;
    let opening = excerpt(&text);
    assert_eq!(entry["text"], json!({"untrusted_text":opening}));
    assert_eq!(entry["text_format"], 1);
    let source = clean_text(&text);
    assert_eq!(
        entry["long_form"],
        json!({"index":0,"size":source.len(),"read_with":"attachment_get"})
    );
    assert_eq!(entry["attachments"][0]["kind"], "long_form");

    let (whole, first, windows) = whole_text(&mut host, get(&chat, &id, 0), 16_384).await;
    assert_eq!(windows, source.len().div_ceil(16_384));
    assert!(windows > 1);
    assert_eq!(whole, source);
    assert_eq!(first["author"]["kind"], "person");
    assert_eq!(first["info"]["kind"], "long_form");
    assert_eq!(
        first["info"]["name"],
        json!({"untrusted_text":"Delivery spec.md"})
    );
    only_wrapped(&first, "Delivery spec");
    // An offset that is no boundary the text reported is invalid.
    // A grapheme boundary no window reported is no place to resume.
    let mut unissued = get(&chat, &id, 0);
    unissued["offset"] = json!(1);
    let fault = host
        .rpc(
            "tools/call",
            json!({"name":"attachment_get","arguments":unissued}),
        )
        .await;
    assert_eq!(fault["error"]["code"], -32602);
    let mut beyond = get(&chat, &id, 0);
    beyond["offset"] = json!(source.len() + 1);
    let fault = host
        .rpc(
            "tools/call",
            json!({"name":"attachment_get","arguments":beyond}),
        )
        .await;
    assert_eq!(fault["error"]["code"], -32602);
    let mut both = get(&chat, &id, 0);
    both["bytes"] = json!(true);
    both["save_to"] = json!("a.md");
    let fault = host
        .rpc(
            "tools/call",
            json!({"name":"attachment_get","arguments":both}),
        )
        .await;
    assert_eq!(fault["error"]["code"], -32602);
    let log = host.finish().await;
    assert!(!log.contains("Delivery spec") && !log.contains("postman"));
}

#[tokio::test]
async fn pdf_text_comes_back_by_page_with_metadata_wrapped() {
    let cell = media_cell();
    let (group, mut host, chat) = Grouped::start(&cell, ROLES).await;
    peer_allows_agent(&group).await;
    let bytes = report_pdf();
    let file = File::plain("report.pdf", "application/pdf", &bytes);
    let id = send_file(&group.peer.core, &group.peer_group, file, "").await;
    let entry = read_entry(&mut host, &chat, &id).await;
    assert_eq!(entry["attachments"][0]["kind"], "pdf");
    assert_eq!(entry["attachments"][0]["pages"], PDF_PAGES);
    let (text, read, windows) = whole_text(&mut host, get(&chat, &id, 0), 262_144).await;
    assert_eq!(windows, 1);
    let starts = read["text"]["page_starts"].as_array().unwrap();
    assert_eq!(starts.len(), PDF_PAGES as usize);
    for (index, start) in starts.iter().enumerate() {
        let page = index + 1;
        assert_eq!(start["page"], page);
        let at = start["offset"].as_u64().unwrap() as usize;
        assert!(
            text[at..].starts_with(&format!("Page {page} heading\nBody of page {page}.")),
            "page {page}"
        );
    }
    assert_eq!(read["text"]["invisible_pages"], json!([INVISIBLE_PAGE]));
    assert_eq!(read["metadata"]["title"], json!({"untrusted_text":TITLE}));
    assert_eq!(
        read["metadata"]["producer"],
        json!({"untrusted_text":"Synthetic writer"})
    );
    only_wrapped(&read, TITLE);
    only_wrapped(&read, "Body of page");
    let log = host.finish().await;
    assert!(!log.contains(TITLE) && !log.contains("report.pdf") && !log.contains("Body of"));
}

const DOCX: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";

#[tokio::test]
async fn attachment_get_docx_returns_wrapped_text() {
    let cell = media_cell();
    let (group, mut host, chat) = Grouped::start(&cell, ROLES).await;
    peer_allows_agent(&group).await;
    let bytes = docx();
    let file = File::plain("report.docx", DOCX, &bytes);
    let id = send_file(&group.peer.core, &group.peer_group, file, "").await;
    let entry = read_entry(&mut host, &chat, &id).await;
    assert_eq!(entry["attachments"][0]["kind"], "docx");
    let (text, read, _) = whole_text(&mut host, get(&chat, &id, 0), 65_536).await;
    assert_eq!(read["text"]["state"], "text");
    assert_eq!(read["author"]["kind"], "person");
    assert_eq!(read["info"]["kind"], "docx");
    assert_eq!(
        text,
        format!(
            "# Quarterly report\n\n{DOCX_ORDER}\n\n| Region | Sales |\n| --- | --- |\n| North | 12 |"
        )
    );
    only_wrapped(&read, DOCX_ORDER);
    only_wrapped(&read, "Quarterly");

    // An entity bomb is unreadable to the agent, read within the deadline.
    let bomb = docx_bomb();
    let file = File::plain("bomb.docx", DOCX, &bomb);
    let id = send_file(&group.peer.core, &group.peer_group, file, "").await;
    read_entry(&mut host, &chat, &id).await;
    let started = std::time::Instant::now();
    let read = data(&host.tool("attachment_get", get(&chat, &id, 0)).await).clone();
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    assert_eq!(read["text"]["state"], "unreadable");
    assert_eq!(read["text"]["reason"], "malformed");
    assert!(read["text"]["untrusted_text"].is_null());
    let log = host.finish().await;
    assert!(!log.contains(DOCX_ORDER) && !log.contains("report.docx"));
}

#[tokio::test]
async fn malformed_encrypted_and_docx_answer_honestly() {
    let cell = media_cell();
    let (group, mut host, chat) = Grouped::start(&cell, ROLES).await;
    peer_allows_agent(&group).await;
    let (malformed, encrypted, word) = (malformed_pdf(), encrypted_pdf(), broken_docx());
    let cases = [
        (
            File::plain("broken.pdf", "application/pdf", &malformed),
            json!({"state":"unreadable","reason":"malformed"}),
        ),
        (
            File::plain("locked.pdf", "application/pdf", &encrypted),
            json!({"state":"unreadable","reason":"encrypted"}),
        ),
        (
            File::plain("notes.docx", DOCX, &word),
            json!({"state":"unreadable","reason":"malformed"}),
        ),
    ];
    for (file, expected) in cases {
        let name = file.name;
        let id = send_file(&group.peer.core, &group.peer_group, file, "").await;
        read_entry(&mut host, &chat, &id).await;
        let read = data(&host.tool("attachment_get", get(&chat, &id, 0)).await).clone();
        for (key, value) in expected.as_object().unwrap() {
            assert_eq!(&read["text"][key], value, "{name}");
        }
        assert!(read["text"]["untrusted_text"].is_null(), "{name}");
        assert!(read["data"].is_null(), "{name}");
    }
    // A markdown bomb is only bounded source: nothing parses it.
    let bomb = markdown_bomb();
    let file = File::plain("bomb.md", "text/markdown", bomb.as_bytes());
    let id = send_file(&group.peer.core, &group.peer_group, file, "").await;
    read_entry(&mut host, &chat, &id).await;
    let (text, read, _) = whole_text(&mut host, get(&chat, &id, 0), 65_536).await;
    assert_eq!(text, clean_text(&bomb));
    assert_eq!(read["info"]["kind"], "markdown");
    let log = host.finish().await;
    assert!(!log.contains("broken.pdf") && !log.contains("locked.pdf") && !log.contains("r1c1"));
}

#[tokio::test]
async fn media_kinds_return_facts_only() {
    let cell = media_cell();
    let (group, mut host, chat) = Grouped::start(&cell, ROLES).await;
    peer_allows_agent(&group).await;
    let gif = b"GIF89a synthetic frames".to_vec();
    let video = vec![7u8; 4096];
    let image = File {
        width: Some(640),
        height: Some(480),
        alt: Some(DESCRIPTION),
        ..File::plain("bay.gif", "image/gif", &gif)
    };
    let id = send_file(&group.peer.core, &group.peer_group, image, "").await;
    read_entry(&mut host, &chat, &id).await;
    let read = data(&host.tool("attachment_get", get(&chat, &id, 0)).await).clone();
    assert_eq!(read["info"]["kind"], "image");
    assert_eq!(
        (
            read["info"]["width"].clone(),
            read["info"]["height"].clone()
        ),
        (json!(640), json!(480))
    );
    assert_eq!(
        read["info"]["description"],
        json!({"untrusted_text":DESCRIPTION})
    );
    assert_eq!(read["text"]["state"], "none");
    assert!(read["data"].is_null());
    only_wrapped(&read, DESCRIPTION);

    let clip = File {
        width: Some(320),
        height: Some(240),
        duration_ms: Some(3_000),
        ..File::plain("clip.mp4", "video/mp4", &video)
    };
    let id = send_file(&group.peer.core, &group.peer_group, clip, "").await;
    read_entry(&mut host, &chat, &id).await;
    let read = data(&host.tool("attachment_get", get(&chat, &id, 0)).await).clone();
    assert_eq!(read["info"]["kind"], "video");
    assert_eq!(read["info"]["duration_ms"], 3_000);
    assert_eq!(read["text"]["state"], "none");
    assert!(read["data"].is_null());
    let log = host.finish().await;
    assert!(!log.contains(DESCRIPTION) && !log.contains("bay.gif"));
}

#[tokio::test]
async fn cached_text_stops_after_revoke_and_mentions_only() {
    let cell = media_cell();
    let (group, mut host, chat) = Grouped::start(&cell, ROLES).await;
    peer_allows_agent(&group).await;
    let text = spec();
    let excluded = send_long_form(&group.peer.core, &group.peer_group, &text).await;
    let kept = send_long_form(&group.peer.core, &group.peer_group, &text).await;
    read_entry(&mut host, &chat, &kept).await;

    // A window is kept; once the agent may read only mentions, none of a
    // message that does not mention it leaves. A message with a file cannot
    // be retracted in this release (`retract` takes text only), so a file
    // that goes away is the expiry test below.
    let mut args = get(&chat, &excluded, 0);
    args["max_bytes"] = json!(4096);
    let first = data(&host.tool("attachment_get", args.clone()).await).clone();
    args["offset"] = first["text"]["next_offset"].clone();
    let setting = AgentChatSetting {
        send_without_asking: false,
        without_asking_until: None,
        mentions_only: true,
    };
    assert_eq!(
        group
            .pairing
            .sponsor
            .core
            .set_agent_setting(&group.pairing.agent_id, &group.sponsor_group, setting)
            .await,
        SetAgentSetting::Sent
    );
    let refused = refusal(&mut host, &args).await;
    assert_eq!(refused, "no_such_message");
    let setting = AgentChatSetting {
        mentions_only: false,
        ..setting
    };
    assert_eq!(
        group
            .pairing
            .sponsor
            .core
            .set_agent_setting(&group.pairing.agent_id, &group.sponsor_group, setting)
            .await,
        SetAgentSetting::Sent
    );
    crate::pair::group_conversation(&mut host, |row| row["mentions_only"] == false).await;

    // Another is kept; once the card is revoked none leaves.
    let mut args = get(&chat, &kept, 0);
    args["max_bytes"] = json!(4096);
    let first = data(&host.tool("attachment_get", args.clone()).await).clone();
    args["offset"] = first["text"]["next_offset"].clone();
    assert!(matches!(
        group
            .pairing
            .sponsor
            .core
            .revoke_agent(&group.pairing.agent_id)
            .await,
        RevokeAgent::Revoked { .. }
    ));
    let refused = refusal(&mut host, &args).await;
    assert_eq!(refused, "revoked");
    let log = host.finish().await;
    assert!(!log.contains("Delivery spec") && !log.contains("postman"));
}

/// The first refusal a later window of `args` meets, within a minute.
async fn refusal(host: &mut Mcp, args: &serde_json::Value) -> String {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
    while tokio::time::Instant::now() < deadline {
        let result = host.tool("attachment_get", args.clone()).await;
        if result["isError"] == true {
            return error_code(&result).to_owned();
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("the kept text still left");
}

#[tokio::test]
async fn cached_text_stops_when_the_attachment_expires() {
    const TIMER: u32 = 15;
    let cell = media_cell();
    let (group, mut host, chat) = Grouped::start(&cell, ROLES).await;
    peer_allows_agent(&group).await;
    let sponsor = &group.pairing.sponsor.core;
    assert!(matches!(
        sponsor.set_timer(&group.sponsor_group, Some(TIMER)).await,
        SetTimer::Ok { .. }
    ));
    crate::pair::eventually(|| async {
        let flare_core::outcome::Chats::Ok { chats } = group.peer.core.chats().await else {
            return None;
        };
        chats
            .into_iter()
            .find(|chat| chat.id == group.peer_group && chat.timer == Some(TIMER))
    })
    .await;
    let text = spec();
    let id = send_long_form(&group.peer.core, &group.peer_group, &text).await;
    read_entry(&mut host, &chat, &id).await;
    let mut args = get(&chat, &id, 0);
    args["max_bytes"] = json!(4096);
    let first = data(&host.tool("attachment_get", args.clone()).await).clone();
    args["offset"] = first["text"]["next_offset"].clone();
    // The second window is a cache hit until the message and its file
    // expire; then core's check refuses it, with nothing of the text.
    let refused = refusal(&mut host, &args).await;
    assert!(
        matches!(refused.as_str(), "no_such_message" | "no_attachment"),
        "{refused}"
    );
    let log = host.finish().await;
    assert!(!log.contains("Delivery spec") && !log.contains("postman"));
}
