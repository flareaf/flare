//! The sponsor's engagement list on a real cell: an open seat comes back
//! with its link, a taken one with none (agents.md A8–A10; keys.md K13).

use super::Registered;
use super::engagement_sponsor::{confirm, request, rig};
use crate::Core;
use crate::engagement::{AcceptEngagement, EngagementStage, Engagements, SponsorEngagement};
use crate::support::{Cell, eventually};

async fn listed(core: &Core) -> Vec<SponsorEngagement> {
    let Engagements::List { items } = core.engagements().await else {
        panic!("list engagements");
    };
    items
}

#[tokio::test]
async fn an_open_seat_has_its_link_and_a_taken_one_has_none() {
    let cell = Cell::start().await;
    let rig = rig(&cell, false).await;
    let request_id = request(&rig.host, true, None).await;
    rig.sponsor.core.drain().await.unwrap();
    let (room, link) = confirm(&rig, &request_id, true).await;

    let items = listed(&rig.sponsor.core).await;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].chat_id, room);
    assert_eq!(items[0].title, "Kitchen remodel quote");
    assert_eq!(items[0].agent_label, "Deploybot");
    assert_eq!(items[0].state, EngagementStage::Open);
    assert_eq!(items[0].link.as_deref(), Some(link.as_str()));

    let client = Registered::original(&cell, "Rae", false).await;
    let AcceptEngagement::Joined { .. } = client.core.accept_engagement(&link).await else {
        panic!("take the seat");
    };
    client.core.flush().await.unwrap();
    let joined = eventually("the sponsor sees the seat taken", || async {
        rig.sponsor.core.drain().await.ok()?;
        listed(&rig.sponsor.core)
            .await
            .into_iter()
            .find(|item| item.chat_id == room && item.state == EngagementStage::Joined)
    })
    .await;
    assert_eq!(joined.link, None);
    assert!(
        listed(&rig.host).await.is_empty(),
        "the agent sponsors none"
    );
}
