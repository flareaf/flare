//! Call drawer redaction, deadlines and replacement (envelopes.md E3; app.md F4).

use std::path::Path;

use super::*;
use crate::notify::Preview;
use crate::outcome::ChatKind;
use crate::store::Store;

#[test]
fn private_incoming_alert_expires_and_missed_video_replaces_it() -> Result<(), StoreError> {
    let store = Store::open(Path::new(":memory:"), &[9; 32])?;
    let conn = store.conn();
    chats::insert(
        conn,
        &chats::NewChat {
            id: "chat",
            mls_group_id: b"chat",
            group_id: Some("chat@cell.test"),
            peer_identity: Some(&[3; 32]),
            name_from_invite: Some("Rae"),
            kind: ChatKind::Person,
        },
        1,
    )?;
    let pending = Pending {
        chat: "chat".into(),
        id: "ring".into(),
        subject: [7; 32],
        offer: "private".into(),
        video: true,
        sent_at: 100,
        ring_until: 50_100,
    };
    calls::insert(conn, &pending)?;
    let notice = CallNotice::ring(&pending);
    for (preview, title, body) in [
        (Preview::NameAndMessage, "Rae", "Incoming video call"),
        (Preview::NameOnly, "Rae", "New message"),
        (Preview::NewMessage, "Flare", "New message"),
    ] {
        rows::set_preview_agents(conn, preview, true)?;
        let ring = Renderer::call(conn, &notice, 50_099)?.ok_or(StoreError::Db)?;
        assert_eq!((ring.title.as_str(), ring.body.as_str()), (title, body));
        let wire = serde_json::to_value(&ring).map_err(|_| StoreError::Db)?;
        assert_eq!(
            wire,
            serde_json::json!({
                "id": "ring", "nativeId": native_id("ring"), "chatId": "chat",
                "title": title, "body": body, "kind": "call", "callId": "ring", "video": true,
                "expiresAt": 50_100,
            })
        );
    }
    assert!(Renderer::call(conn, &notice, 50_100)?.is_none());
    assert!(calls::close(conn, "chat", "ring", 50_100, 100_100)?);
    assert!(Renderer::call(conn, &notice, 50_099)?.is_none());
    rows::set_preview_agents(conn, Preview::NameAndMessage, true)?;
    let missed = Renderer::call(
        conn,
        &CallNotice::missed("chat", "ring", true, true),
        50_100,
    )?
    .ok_or(StoreError::Db)?;
    let wire = serde_json::to_value(&missed).map_err(|_| StoreError::Db)?;
    assert_eq!(wire["nativeId"], native_id("ring"));
    assert_eq!(wire["body"], "Missed video call");
    assert!(wire.get("expiresAt").is_none());
    Ok(())
}
