//! The bridge shapes of a few outcomes (docs/guidelines/app.md F3, F6).

use super::*;

#[test]
fn results_serialize_to_the_bridge_shapes() -> Result<(), serde_json::Error> {
    let started = serde_json::to_string(&Accept::Started {
        chat_id: "c".into(),
    })?;
    assert_eq!(started, r#"{"status":"started","chatId":"c"}"#);
    let none = serde_json::to_string(&AccountState::None)?;
    assert_eq!(none, r#"{"status":"none"}"#);
    let code = serde_json::to_string(&CodeKind::DeviceLink)?;
    assert_eq!(code, r#"{"kind":"device_link"}"#);
    let summary = serde_json::to_value(ChatSummary {
        id: "c".into(),
        name: None,
        name_from_invite: Some("Ben".into()),
        group_photo: None,
        photo_stamp: None,
        last: None,
        unread: 0,
        timer: None,
        notify: NotifyLevel::All,
        unread_mention: false,
        mute_until: None,
        updated_at: 1,
        state: ChatState::Active,
        composer: Composer::Open,
        kind: ChatKind::Group,
        people: 3,
        agents: 0,
        contact_id: None,
        verification: None,
        key_change_seen: false,
        draft: false,
        engagement: None,
    })?;
    assert_eq!(summary["nameFromInvite"], "Ben");
    assert_eq!(summary["updatedAt"], 1);
    assert_eq!(summary["state"], "active");
    assert_eq!(summary["kind"], "group");
    assert_eq!(summary["composer"], serde_json::json!({"status":"open"}));
    assert!(summary.get("keyChangeSeen").is_none());
    assert!(summary.get("draft").is_none());
    Ok(())
}

#[test]
fn the_contact_result_exposes_status_without_token_fields() -> Result<(), serde_json::Error> {
    let result = serde_json::to_value(ContactResult::Ok {
        contact: Contact {
            id: "opaque".into(),
            name: None,
            chat_id: Some("chat".into()),
            reachable: true,
            blocked: false,
            verification: Verification::Unverified,
            handle: None,
            moved_handle: None,
        },
    })?;
    assert_eq!(
        result,
        serde_json::json!({
            "status": "ok",
            "contact": {
                "id": "opaque", "name": null, "chatId": "chat",
                "reachable": true, "blocked": false, "verification": "unverified"
            }
        })
    );
    Ok(())
}
