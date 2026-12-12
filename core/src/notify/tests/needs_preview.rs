//! Lock-screen action and held-send preview redaction (E3; wireframe 7.5).
use super::*;
use crate::outcome::FileLine;
use serde_json::json;
fn ask(from_agent: bool) -> NeedsYouItem {
    NeedsYouItem::Ask {
        ask_id: "pick".into(),
        chat_id: ROOM.into(),
        from_name: Some("Deploybot".into()),
        from_agent,
        question: "Deploy v2.4 to production?".into(),
        options: vec!["Deploy".into(), "Wait".into(), "Cancel".into()],
        at: 1,
    }
}

fn held(content: HeldContent) -> NeedsYouItem {
    NeedsYouItem::HeldSend {
        send_id: "review".into(),
        agent_id: "private-agent-id".into(),
        agent_label: "Deploybot".into(),
        chat_id: ROOM.into(),
        chat_name: Some("private group name".into()),
        content,
        at: 1,
        review: None,
    }
}

fn file() -> FileLine {
    FileLine {
        name: "private filename".into(),
        media_type: "image/png".into(),
        size: 4,
    }
}

#[test]
fn ask_and_hold_keep_only_the_action_metadata_allowed_by_the_preview() {
    for (preview, title, body, send_title, send_body, actions) in [
        (
            Preview::NameAndMessage,
            "Deploybot asks",
            "Deploy v2.4 to production?",
            "Deploybot is waiting to send",
            "2 files",
            true,
        ),
        (
            Preview::NameOnly,
            "Deploybot asks",
            "New message",
            "Deploybot is waiting to send",
            "New message",
            true,
        ),
        (
            Preview::NewMessage,
            "Flare",
            "New message",
            "Flare",
            "New message",
            false,
        ),
    ] {
        let renderer = Renderer {
            preview,
            agents: true,
        };
        let ask = renderer.needs_you(ask(true));
        let media = renderer.needs_you(held(HeldContent::Media {
            files: vec![file(), file()],
            caption: Some("private caption".into()),
        }));
        let options = if actions {
            vec!["Deploy", "Wait", "Cancel"]
        } else {
            Vec::new()
        };
        assert_eq!(
            serde_json::to_value(ask).ok(),
            Some(json!({
                "id": "pick", "chatId": ROOM, "nativeId": native_id("pick"),
                "kind": "ask", "askId": "pick", "options": options,
                "title": title, "body": body,
            }))
        );
        assert_eq!(
            serde_json::to_value(media).ok(),
            Some(json!({
                "id": "review", "chatId": ROOM, "nativeId": native_id("review"),
                "kind": "held_send", "sendId": "review", "actions": actions,
                "title": send_title, "body": send_body,
            }))
        );
    }
}

#[test]
fn agents_switch_leaves_people_asks_on_and_previews_held_text_or_question() {
    let off = Renderer {
        preview: Preview::NameAndMessage,
        agents: false,
    };
    let on = Renderer {
        preview: Preview::NameAndMessage,
        agents: true,
    };
    assert!(off.needs_you(ask(true)).is_none());
    assert!(
        matches!(off.needs_you(ask(false)), Some(one) if one.body == "Deploy v2.4 to production?")
    );
    for content in [
        HeldContent::Text {
            body: "Ready?".into(),
            chars: 6,
            links: 0,
        },
        HeldContent::Ask {
            question: "Ready?".into(),
            options: vec!["Do not draw this".into()],
        },
    ] {
        assert!(off.needs_you(held(content.clone())).is_none());
        assert!(matches!(
            on.needs_you(held(content)),
            Some(one) if one.body == "Ready?" &&
                matches!(&one.kind, NotificationKind::HeldSend { send_id, actions: true } if send_id == "review")
        ));
    }
}
