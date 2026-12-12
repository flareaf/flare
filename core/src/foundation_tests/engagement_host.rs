//! Task 07: an invite that expires unjoined reaches the agent host once as
//! `expired`, through the cell's own seat payload, as the hourly sweeper
//! would queue it (docs/guidelines/agents.md A8–A10;
//! docs/guidelines/delivery.md D2).

use super::engagement_sponsor::{confirm, rig};
use crate::Core;
use crate::agents::host::{
    HostCreate, HostCursor, HostEngagementAsk, HostEngagementEvent, HostEngagementState as State,
};
use crate::net::mailbox::{Item, Kind};
use crate::store::{account, chats, engagements};
use crate::support::{Cell, eventually};

async fn heard(host: &Core, cursor: &mut HostCursor) -> Vec<HostEngagementEvent> {
    let (page, next) = host
        .host_new_since(*cursor, crate::agents::host::STDIO_CONSUMER)
        .await
        .unwrap();
    *cursor = next;
    page.into_iter()
        .filter_map(|message| message.engagement)
        .collect()
}

#[tokio::test]
async fn an_invite_that_expires_unjoined_reaches_the_host_once() {
    let cell = Cell::start().await;
    let rig = rig(&cell, false).await;
    let mut cursor = rig.host.host_cursor().await.unwrap();
    let ask = HostEngagementAsk {
        title: "Kitchen remodel quote".into(),
        purpose: "Gather dates and a budget.".into(),
        opener: "Hi!".into(),
        opener_format: None,
        recipient_handle: None,
        lifetime_days: 7,
        reply_without_asking: true,
    };
    let HostCreate::Requested { engagement_id } = rig.host.host_engagement_create(ask).await else {
        panic!("ask for an engagement");
    };
    rig.sponsor.core.drain().await.unwrap();
    let (sponsor_room, _) = confirm(&rig, &engagement_id, true).await;
    let mls_id = rig
        .sponsor
        .core
        .with_session(|s| {
            Ok(chats::by_id(s.store.conn(), &sponsor_room)?
                .unwrap()
                .mls_group_id)
        })
        .await
        .unwrap();
    eventually("the host hears ready", || async {
        rig.host
            .with_session(|s| {
                Ok(engagements::room_row(s.store.conn(), &mls_id)?.map(|room| room.selector))
            })
            .await
            .unwrap()
    })
    .await;
    let mut events = Vec::new();
    while events.is_empty() {
        events = heard(&rig.host, &mut cursor).await;
    }
    assert_eq!(events[0].state, State::Ready);

    // The cell's `seat` notice, twice: the second changes nothing.
    rig.host
        .with_session(|s| {
            let conn = s.store.conn();
            let chat_id = crate::store::agent_activity::visible_chat_id(conn, &mls_id)?.unwrap();
            let chat = chats::by_id(conn, &chat_id)?.unwrap();
            let selector = engagements::room_row(conn, &mls_id)?.unwrap().selector;
            for _ in 0..2 {
                let cursor = account::mailbox_cursor(s.store.conn())?;
                let item = Item {
                    seq: cursor.since.unwrap_or_default() + 1,
                    kind: Kind::Seat,
                    group_id: chat.group_id.clone(),
                    bytes: serde_json::to_vec(
                        &serde_json::json!({"selector":selector, "state":"expired"}),
                    )
                    .unwrap(),
                };
                crate::receive::apply(s, cursor, &item, None, None)?;
            }
            Ok(())
        })
        .await
        .unwrap();
    let events = heard(&rig.host, &mut cursor).await;
    let states: Vec<_> = events
        .iter()
        .map(|event| (event.state, event.by.clone()))
        .collect();
    assert_eq!(states, [(State::Expired, None)]);
    assert_eq!(events[0].id, engagement_id);
    let list = rig.host.host_engagements().await.unwrap();
    assert_eq!(list[0].state, Some(State::Expired));
    assert_eq!(list[0].link, None);
}
