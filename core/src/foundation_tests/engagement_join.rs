//! Task 05: a person opens an engagement link, sees its lander checked and
//! the sponsor verified, and joins the room by external commit with no
//! device of the sponsor's online; or declines, with or without an account
//! (docs/guidelines/agents.md A8; docs/guidelines/envelopes.md E7–E9;
//! docs/guidelines/keys.md K6, K13). A joiner on another cell is
//! server/tests/engagement_join.rs's: this rig has one cell.

use std::time::Duration;

use tokio::time::{Instant, sleep_until};

use super::Registered;
use super::engagement_sponsor::{confirm, request, rig, room_epoch};
use crate::Core;
use crate::clock::unix_seconds;
use crate::codec::b64url;
use crate::credential::Kind;
use crate::engagement::{
    self, AcceptEngagement, Bundle, DeclineEngagement, EngagementPreview, OpenEngagement, Refused,
    checked, seal, sign_lander, verify_lander,
};
use crate::invite::{self, Code};
use crate::outcome::{
    ChatKind, Chats, Composer, GroupInfoResult, Messages, SystemLine, UpdateKeys, Verification,
};
use crate::store::{agents, chats, contacts, engagements};
use crate::support::{Cell, Device};

/// The key log proves an account once its leaf settles (the cell's
/// `SETTLE_SECS`, and a second more).
const SETTLE: Duration = Duration::from_secs(11);

async fn preview(core: &Core, link: &str) -> EngagementPreview {
    match core.open_engagement(link).await {
        OpenEngagement::Ready { preview } => *preview,
        other => panic!("open the link: {other:?}"),
    }
}

/// The sealed bundle as the cell serves it now.
async fn sealed(core: &Core, link: &str) -> Vec<u8> {
    let Code::Engagement { token, .. } = invite::read(link) else {
        panic!("an engagement link");
    };
    let net = core.with_session(|s| Ok(s.net.clone())).await.unwrap();
    let sealed = crate::net::engagements::fetch(&net.client, &token);
    sealed.await.unwrap().unwrap().bundle
}

#[tokio::test]
async fn a_person_opens_the_link_and_joins_with_no_sponsor_device_online() {
    let cell = Cell::start().await;
    let rig = rig(&cell, true).await;
    let settles = Instant::now() + SETTLE;
    let request_id = request(&rig.host, true, None).await;
    rig.sponsor.core.drain().await.unwrap();
    let (room, link) = confirm(&rig, &request_id, true).await;
    let agent = rig
        .sponsor
        .core
        .with_session(|s| Ok(agents::by_id(s.store.conn(), &rig.agent_id)?.unwrap().key))
        .await
        .unwrap();

    // Before any account: the lander as the link says, and no seat taken.
    let disk = Device::new(&cell.addr);
    let (bare, _) = disk.open();
    let unverified = preview(&bare, &link).await;
    assert!(!unverified.sponsor_verified);
    assert_eq!(unverified.sponsor_name, "Jordan");
    assert_eq!(unverified.agent_label, "Deploybot");
    assert_eq!(unverified.ai.name, "Claude");
    assert_eq!(unverified.title, "Kitchen remodel quote");
    assert_eq!(unverified.purpose, "Dates and a budget, please.");
    assert_eq!(unverified.recipient_is_me, None);
    assert_eq!(
        bare.accept_engagement(&link).await,
        AcceptEngagement::NoAccount
    );

    // A fresh account sees the sponsor verified once the leaf settled.
    let rae = Registered::original(&cell, "Rae", false).await;
    sleep_until(settles).await;
    let verified = preview(&rae.core, &link).await;
    assert!(verified.sponsor_verified);
    assert_eq!(verified.title, unverified.title);

    // The room moves on after Rae read the bundle: her first join is stale,
    // and Accept reads the bundle again and joins at the room's new epoch.
    let stale = sealed(&rae.core, &link).await;
    let before = room_epoch(&rig.sponsor.core, &room).await;
    assert_eq!(
        rig.sponsor.core.update_keys(&room).await,
        UpdateKeys::Queued
    );
    let moved = room_epoch(&rig.sponsor.core, &room).await;
    assert!(moved > before);
    let AcceptEngagement::Joined { chat_id } = rae.core.accept_engagement_from(&link, stale).await
    else {
        panic!("Rae joins the room");
    };

    // Rae is in the room with the agent and both of the sponsor's devices.
    let (leaves, epoch, mls_id) = rae
        .core
        .with_session(|s| {
            let chat = chats::by_id(s.store.conn(), &chat_id)?.unwrap();
            assert!(chat.group_id.is_some());
            assert_eq!(chat.kind, ChatKind::Group);
            let group = s.mls.load_group(&chat.mls_group_id)?.unwrap();
            let leaves: Vec<_> = crate::mls::members(&group)
                .map(|leaf| leaf.unwrap().1)
                .collect();
            // The seat is spent: the link is kept, never sealed again.
            assert!(engagements::open_seats(s.store.conn())?.is_empty());
            assert!(engagements::room(s.store.conn(), &chat.mls_group_id)?.is_some());
            Ok((leaves, group.epoch().as_u64(), chat.mls_group_id))
        })
        .await
        .unwrap();
    assert!(epoch > moved);
    // Every leaf the sponsor's device holds, and Rae's.
    let (sponsor_room, sponsor_leaves) = rig
        .sponsor
        .core
        .with_session(|s| {
            let chat = chats::by_id(s.store.conn(), &room)?.unwrap();
            let group = s.mls.load_group(&chat.mls_group_id)?.unwrap();
            let leaves: Vec<_> = crate::mls::members(&group)
                .map(|leaf| leaf.unwrap().1.subject_key)
                .collect();
            Ok((chat.mls_group_id, leaves))
        })
        .await
        .unwrap();
    assert_eq!(mls_id, sponsor_room);
    assert_eq!(leaves.len(), sponsor_leaves.len() + 1);
    assert!(
        sponsor_leaves
            .iter()
            .all(|key| leaves.iter().any(|leaf| leaf.subject_key == *key))
    );
    let sponsor_devices = leaves
        .iter()
        .filter(|leaf| leaf.kind == Kind::Device && leaf.identity == rig.sponsor.identity);
    assert!(sponsor_devices.count() >= 1);
    assert!(
        leaves
            .iter()
            .any(|leaf| leaf.kind == Kind::Agent && leaf.subject_key == agent)
    );
    assert!(leaves.iter().any(|leaf| leaf.identity == rae.identity));

    // Accept was the consent (Q31): the opener first, the composer open.
    let Messages::Ok { chat, messages, .. } = rae.core.messages(&chat_id, None, None).await else {
        panic!("Rae's room");
    };
    assert_eq!(chat.composer, Composer::Open);
    // The list shows the opener as the room's first message.
    let last = chat.last.as_ref().map(|last| last.text.as_str());
    assert_eq!(last, Some("Hi! Jordan asked me to collect two things."));
    let Chats::Ok { chats } = rae.core.chats().await else {
        panic!("Rae's chats");
    };
    let listed = chats.iter().find(|listed| listed.id == chat_id).unwrap();
    assert_eq!(listed.last.as_ref().map(|last| last.text.as_str()), last);
    // The sponsor shows by the name the link gave, the key log vouching
    // for it once more after the join, and stays no contact.
    let GroupInfoResult::Ok { info } = rae.core.group_info(&chat_id).await else {
        panic!("Rae's room info");
    };
    let sponsor = info.members.iter().find(|member| member.sponsor).unwrap();
    assert_eq!(sponsor.name.as_deref(), Some("Jordan"));
    assert_eq!(sponsor.verification, Some(Verification::Automatic));
    let contact = rae.core.with_session(|s| {
        Ok(contacts::row_by_identity(
            s.store.conn(),
            &rig.sponsor.identity,
        )?)
    });
    assert!(contact.await.unwrap().is_none());
    let opener = messages
        .iter()
        .find_map(|message| match message.system.as_deref() {
            Some(SystemLine::EngagementOpener { agent, text }) => {
                Some((agent.clone(), text.clone()))
            }
            _ => None,
        });
    let (said_by, text) = opener.unwrap();
    assert_eq!(said_by.name.as_deref(), Some("Deploybot"));
    assert_eq!(text.title, "Kitchen remodel quote");
    assert_eq!(text.opener, "Hi! Jordan asked me to collect two things.");
    // Her allow and profile go out; the spent seat is not sealed again.
    rae.core.flush().await.unwrap();

    // The cell spent the seat: nobody opens or takes it again.
    assert_eq!(bare.open_engagement(&link).await, OpenEngagement::Gone);
    assert_eq!(
        rae.core.accept_engagement(&link).await,
        AcceptEngagement::Gone
    );
}

#[tokio::test]
async fn a_named_recipient_alone_may_accept_and_declining_needs_no_account() {
    let cell = Cell::start().await;
    let rig = rig(&cell, false).await;
    let sam = Registered::original(&cell, "Sam", false).await;
    let rae = Registered::original(&cell, "Rae", false).await;

    // A link for Sam: Rae sees it is not hers and cannot take it.
    let for_sam = request(&rig.host, false, Some(b64url(&sam.identity))).await;
    rig.sponsor.core.drain().await.unwrap();
    let (_, link) = confirm(&rig, &for_sam, false).await;
    assert_eq!(preview(&rae.core, &link).await.recipient_is_me, Some(false));
    assert_eq!(
        rae.core.accept_engagement(&link).await,
        AcceptEngagement::NotForYou
    );
    assert_eq!(preview(&sam.core, &link).await.recipient_is_me, Some(true));

    // A lander the sponsor signed, but not the one the room names, is
    // refused before anything shows; a lander past its time is spent.
    let Code::Engagement { token, key } = invite::read(&link) else {
        panic!("an engagement link");
    };
    let served = sealed(&rae.core, &link).await;
    let bundle = engagement::open(&key, &token.selector, &served).unwrap();
    let (mut lander, _) = verify_lander(&bundle.lander).unwrap();
    let expires_at = lander.expires_at;
    lander.title = "Something else".into();
    let vault = rig.sponsor.core.read_vault().await.unwrap().unwrap();
    let tampered = Bundle {
        lander: sign_lander(&vault.identity, &lander).unwrap(),
        ..bundle
    };
    let resealed = seal(&key, &token.selector, &tampered).unwrap();
    let refused = |sealed: &[u8], now| checked(&token, &key, sealed, now).err();
    assert_eq!(refused(&resealed, unix_seconds()), Some(Refused::Invalid));
    assert_eq!(refused(&served, unix_seconds()), None);
    assert_eq!(refused(&served, expires_at), Some(Refused::Gone));

    // Declining needs no account, and spends the seat for everyone.
    let open_to_all = request(&rig.host, false, None).await;
    rig.sponsor.core.drain().await.unwrap();
    let (_, link) = confirm(&rig, &open_to_all, false).await;
    let disk = Device::new(&cell.addr);
    let (bare, _) = disk.open();
    assert_eq!(preview(&bare, &link).await.recipient_is_me, None);
    assert_eq!(
        bare.decline_engagement(&link).await,
        DeclineEngagement::Declined
    );
    assert_eq!(
        bare.decline_engagement(&link).await,
        DeclineEngagement::Gone
    );
    assert_eq!(rae.core.open_engagement(&link).await, OpenEngagement::Gone);
    assert_eq!(
        rae.core.accept_engagement(&link).await,
        AcceptEngagement::Gone
    );
}
