//! Sponsor close, decline and expiry (docs/guidelines/agents.md A10;
//! docs/guidelines/delivery.md D2). Real decline from the cell; expiry uses
//! its identical seat payload rather than waiting for the hourly sweeper.

use super::*;
use crate::codec::unb64url;
use crate::engagement::{DeclineEngagement, OpenEngagement};
use crate::net::mailbox::{Item, Kind};
use crate::store::account;

#[tokio::test]
async fn engagement_lifecycle_sponsor_close_decline_and_expiry() {
    let cell = Cell::start().await;
    let rig = rig(&cell, false).await;
    let client = Registered::original(&cell, "Rae", false).await;

    let (early, link) = opened(&rig).await;
    assert_eq!(
        rig.sponsor.core.close_engagement(&early).await,
        CloseEngagement::Queued
    );
    rig.sponsor.core.flush().await.unwrap();
    assert_eq!(
        room(&rig.sponsor.core, &early).await.composer,
        Composer::Closed
    );
    assert_eq!(
        client.core.open_engagement(&link).await,
        OpenEngagement::Gone
    );

    let (declined, link) = opened(&rig).await;
    assert_eq!(
        client.core.decline_engagement(&link).await,
        DeclineEngagement::Declined
    );
    rig.sponsor.core.drain().await.unwrap();
    rig.sponsor.core.flush().await.unwrap();
    assert_eq!(
        room(&rig.sponsor.core, &declined).await.composer,
        Composer::Closed
    );

    let (expired, _) = opened(&rig).await;
    rig.sponsor
        .core
        .with_session(|s| {
            let chat = chats::by_id(s.store.conn(), &expired)?.unwrap();
            let held = engagements::room_row(s.store.conn(), &chat.mls_group_id)?.unwrap();
            let cursor = account::mailbox_cursor(s.store.conn())?;
            let mut item = Item {
                seq: cursor.since.unwrap_or_default() + 1,
                kind: Kind::Seat,
                group_id: chat.group_id,
                bytes: serde_json::to_vec(
                    &serde_json::json!({"selector":"unknown", "state":"expired"}),
                )
                .unwrap(),
            };
            let applied = crate::receive::apply(s, cursor, &item, None, None)?;
            assert!(
                matches!(&applied, crate::receive::Applied::New(events, _) if events.is_empty())
            );
            assert!(
                engagements::room_row(s.store.conn(), &chat.mls_group_id)?
                    .unwrap()
                    .ended
                    .is_none()
            );
            let cursor = account::mailbox_cursor(s.store.conn())?;
            item.seq += 1;
            item.bytes = serde_json::to_vec(
                &serde_json::json!({"selector":held.selector, "state":"expired"}),
            )
            .unwrap();
            crate::receive::apply(s, cursor, &item, None, None)?;
            assert_eq!(
                engagements::room_row(s.store.conn(), &chat.mls_group_id)?
                    .unwrap()
                    .ended,
                Some(engagements::Ended::Expired)
            );
            Ok(())
        })
        .await
        .unwrap();
    rig.sponsor.core.flush().await.unwrap();
    assert_eq!(
        room(&rig.sponsor.core, &expired).await.composer,
        Composer::Closed
    );

    // Grant-bound clients and sponsor-observed lifetime have distinct deadlines.
    let (lifetime, link) = opened(&rig).await;
    let AcceptEngagement::Joined { chat_id } = client.core.accept_engagement(&link).await else {
        panic!("join lifetime room");
    };
    client.core.flush().await.unwrap();
    rig.sponsor.core.drain().await.unwrap();
    rig.sponsor
        .core
        .with_session(|s| {
            let chat = chats::by_id(s.store.conn(), &lifetime)?.unwrap();
            let held = engagements::room_row(s.store.conn(), &chat.mls_group_id)?.unwrap();
            let state = engagements::room(s.store.conn(), &chat.mls_group_id)?.unwrap();
            let (grant, _) =
                crate::engagement::verify_grant(&unb64url(&state.grant).unwrap()).unwrap();
            assert!(held.closes_at < grant.closes_at);
            // Advance this room's local lifetime deadline, not the clock used to sign requests.
            s.store
                .conn()
                .execute(
                    "UPDATE engagements SET closes_at = 1 WHERE mls_id = ?1",
                    [&chat.mls_group_id],
                )
                .unwrap();
            Ok(())
        })
        .await
        .unwrap();
    rig.sponsor.core.flush().await.unwrap();
    client.core.drain().await.unwrap();
    assert_eq!(
        room(&client.core, &chat_id).await.composer,
        Composer::Closed
    );
}
