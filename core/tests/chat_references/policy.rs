//! Who may pin: a person's device that may post in an active conversation
//! between people, checked when queued and again before sealing; never an
//! agent, for itself or its sponsor (ARCHITECTURE.md §6, D10;
//! docs/guidelines/agents.md A5; docs/guidelines/envelopes.md E4).

use std::time::Duration;

use flare_core::Core;
use flare_core::notify::Drained;
use flare_core::outcome::{
    ChatKind, Chats, Composer, Contacts, CreateGroup, Event, GroupChange, GroupInfoResult,
    GroupSettings, MessageState, React, ReferenceKind, References, Roles, SetPinned, SetPrivacy,
    SetSaved, Who,
};

use super::{agent, arrived, refs, shelf_is, timeline};
use crate::support::people::{chat_named, connect, create_account, make_account, send};
use crate::support::{Cell, Device, eventually};

const ROOM: &str = "Pin policy room";
const FIRST: &str = "Fixture an admin posted";

async fn reachable(core: &Core, name: &str) -> String {
    eventually(&format!("{name} can be added"), || async {
        let Contacts::Ok { contacts } = core.contacts().await else {
            return None;
        };
        contacts
            .into_iter()
            .find(|row| row.reachable && row.name.as_deref() == Some(name))
            .map(|row| row.id)
    })
    .await
}

/// Ana's room with Ben; gives (Ana's room id, Ben's room id).
async fn room(ana: &Core, ben: &Core, ben_id: String) -> (String, String) {
    let CreateGroup::Started { chat_id } = ana.create_group(ROOM, &[ben_id], false).await else {
        panic!("could not create {ROOM}");
    };
    let ben_room = eventually("both devices have installed the room", || async {
        let chat = chat_named(ben, ROOM).await?;
        matches!(ana.group_info(&chat_id).await, GroupInfoResult::Ok { .. }).then_some(chat.id)
    })
    .await;
    (chat_id, ben_room)
}

#[tokio::test(flavor = "multi_thread")]
async fn admins_only_posting_restricts_pins_when_queued_and_again_before_sealing() {
    let cell = Cell::start().await;
    let ann = make_account(&cell, "Ann").await;
    let ben_install = Device::new(&cell.addr);
    let ben = ben_install.start();
    create_account(&ben.core, "Ben").await;
    connect(&ann, &ben).await;
    let ben_id = reachable(&ann.core, "Ben").await;
    let (room, ben_room) = room(&ann.core, &ben.core, ben_id).await;
    send(&ann.core, &room, FIRST).await;
    let first = arrived(&ben.core, &ben_room, FIRST, MessageState::Received).await;
    arrived(&ann.core, &room, FIRST, MessageState::Sent).await;
    assert_eq!(
        ann.core.set_pinned(&room, &first.id, true).await,
        SetPinned::Ok { pinned: true }
    );
    shelf_is(&ben.core, &ben_room, &[&first.id]).await;

    // Ben unpins while he may post, with his mailbox loop stopped: his own
    // shelf shows the unpin while it waits to be sent.
    ben.stop().await;
    let (offline, _) = ben_install.open();
    assert_eq!(
        offline.set_pinned(&ben_room, &first.id, false).await,
        SetPinned::Ok { pinned: false }
    );
    assert!(
        refs(&offline, Some(&ben_room), ReferenceKind::Pinned)
            .await
            .is_empty()
    );
    drop(offline);
    let admins = GroupSettings {
        send_messages: Some(Who::Admins),
        ..GroupSettings::default()
    };
    assert_eq!(
        ann.core.set_group_settings(&room, admins).await,
        GroupChange::Done
    );
    // Ben learns of the change before his outbox runs again.
    let (catching_up, _) = ben_install.open();
    assert!(matches!(
        catching_up.drain_once(Duration::from_secs(15)).await,
        Drained::Ok { complete: true, .. }
    ));
    drop(catching_up);
    let ben = ben_install.start();
    eventually("Ben's composer is admins-only", || async {
        chat_named(&ben.core, ROOM)
            .await
            .filter(|chat| chat.composer == Composer::AdminsOnly)
    })
    .await;
    // Ben may still react; his queue reaches that only past the stale unpin.
    assert!(matches!(
        ben.core.react(&ben_room, &first.id, Some("👍")).await,
        React::Ok { .. }
    ));
    eventually("Ann sees Ben's reaction", || async {
        timeline(&ann.core, &room)
            .await
            .iter()
            .any(|row| row.id == first.id && row.reactions.iter().any(|seen| !seen.mine))
            .then_some(())
    })
    .await;
    shelf_is(&ann.core, &room, &[&first.id]).await;
    // The refused unpin is dropped: Ben sees the accepted pin again, told so.
    let pins = shelf_is(&ben.core, &ben_room, &[&first.id]).await;
    let by = pins[0].pinned_by.as_ref().expect("who pinned it");
    assert_eq!(by.sender.name.as_deref(), Some("Ann"));
    assert!(
        ben.events
            .lock()
            .expect("Ben's events")
            .contains(&Event::ReferencesChanged {
                chat_id: ben_room.clone()
            })
    );

    for pinned in [false, true] {
        assert_eq!(
            ben.core.set_pinned(&ben_room, &first.id, pinned).await,
            SetPinned::NotAllowed
        );
    }
    assert_eq!(
        ben.core.set_saved(&ben_room, &first.id, true).await,
        SetSaved::Ok { saved: true },
        "a private save needs no right to post"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_never_pins_for_itself_or_its_sponsor() {
    let cell = Cell::start().await;
    let ana = make_account(&cell, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    connect(&ana, &ben).await;
    let ben_id = reachable(&ana.core, "Ben").await;
    assert_eq!(
        ana.core.set_privacy("new_group_agents", "allow").await,
        SetPrivacy::Ok
    );
    let (room, ben_room) = room(&ana.core, &ben.core, ben_id).await;
    send(&ana.core, &room, FIRST).await;
    let target = arrived(&ana.core, &room, FIRST, MessageState::Sent).await;
    let roles = Roles {
        read: true,
        ..Roles::default()
    };
    let (host, _install, _) = agent::admit(&cell.addr, &ana.core, &room, roles).await;
    let host_room = eventually("the agent lists the room", || async {
        let Chats::Ok { chats } = host.core.chats().await else {
            return None;
        };
        chats
            .into_iter()
            .find(|chat| chat.kind == ChatKind::Group)
            .map(|chat| chat.id)
    })
    .await;
    assert_eq!(
        host.core.set_pinned(&host_room, &target.id, true).await,
        SetPinned::NotAllowed
    );
    // Ben has not answered about the agent he did not add: a pin, like his
    // texts, waits for that, so none is queued.
    eventually("Ben is asked about the agent", || async {
        chat_named(&ben.core, ROOM)
            .await
            .filter(|chat| matches!(chat.composer, Composer::NeedsConsent { .. }))
    })
    .await;
    assert_eq!(
        ben.core.set_pinned(&ben_room, &target.id, true).await,
        SetPinned::Held
    );
    assert_eq!(
        host.core
            .list_references(None, ReferenceKind::Pinned, None)
            .await,
        References::NotFound
    );
    assert_eq!(
        host.core.set_saved(&host_room, &target.id, true).await,
        SetSaved::NotFound
    );
    let Chats::Ok { chats } = ana.core.chats().await else {
        panic!("Ana lists her chats");
    };
    let sponsor_chat = chats
        .into_iter()
        .find(|chat| chat.kind == ChatKind::Agent)
        .expect("Ana's chat with her agent")
        .id;
    assert_eq!(
        ana.core.set_pinned(&sponsor_chat, &target.id, true).await,
        SetPinned::NotAllowed,
        "the sponsor's chat with an agent has no shared pins"
    );
    // A person still pins in a room an agent reads.
    assert_eq!(
        ana.core.set_pinned(&room, &target.id, true).await,
        SetPinned::Ok { pinned: true }
    );
}
