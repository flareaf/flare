//! Inline group photos through MLS settings commits and Welcomes
//! (ARCHITECTURE.md §4, §7; docs/guidelines/app.md F2, F5; wireframe 4.4).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use flare_core::Core;
use flare_core::outcome::{
    ChatKind, Contacts, CreateGroup, GroupChange, GroupInfo, GroupInfoResult, GroupSettings,
    ServerInfo, Who,
};
use support::people::{chat_named, connect, make_account};
use support::{Cell, Running, eventually};

const ROOM: &str = "Launch crew";
const RENAMED: &str = "Launch day";
// Base64url of the JPEG signature; the command checks the signature, not image pixels.
const PHOTO: &str = "_9j_";

async fn reachable(core: &Core, name: &str) -> String {
    eventually("contact can be invited", || async {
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

async fn room(cell: &Cell) -> (Running, String, Running, String) {
    let ann = make_account(cell, "Ann").await;
    let ben = make_account(cell, "Ben").await;
    connect(&ann, &ben).await;
    let contact = reachable(&ann.core, "Ben").await;
    let CreateGroup::Started { chat_id } = ann.core.create_group(ROOM, &[contact], false).await
    else {
        panic!("group creation failed");
    };
    let ben_chat = eventually("Ben received the Welcome", || async {
        chat_named(&ben.core, ROOM)
            .await
            .filter(|row| row.kind == ChatKind::Group && row.people == 2)
            .map(|row| row.id)
    })
    .await;
    (ann, chat_id, ben, ben_chat)
}

async fn info(core: &Core, chat: &str) -> Option<GroupInfo> {
    match core.group_info(chat).await {
        GroupInfoResult::Ok { info } => Some(info),
        _ => None,
    }
}

#[tokio::test]
async fn group_photo_reaches_members_and_survives_other_settings_until_cleared() {
    let cell = Cell::start_with(&[("FLARE_MEDIA", "on"), ("FLARE_BLOB_MIN_FREE_BYTES", "1")]).await;
    let (ann, ann_chat, ben, ben_chat) = room(&cell).await;
    for core in [&ann.core, &ben.core] {
        assert!(matches!(
            core.server_info().await,
            ServerInfo::Known { media: true, .. }
        ));
    }
    for invalid in [
        "data:image/jpeg;base64,/9j/".to_owned(),
        "YWJj".to_owned(),
        format!("{PHOTO}{}", "A".repeat(8192)),
    ] {
        assert_eq!(
            ann.core.set_group_photo(&ann_chat, Some(invalid)).await,
            GroupChange::Failed
        );
    }
    // In a small group, the initial policy lets a member set the photo.
    assert_eq!(
        ben.core
            .set_group_photo(&ben_chat, Some(PHOTO.to_owned()))
            .await,
        GroupChange::Done
    );
    eventually("Ann received the inline photo", || async {
        info(&ann.core, &ann_chat)
            .await
            .filter(|row| row.group_photo.as_deref() == Some(PHOTO))
    })
    .await;

    assert_eq!(
        ann.core
            .set_group_settings(
                &ann_chat,
                GroupSettings {
                    name: Some(RENAMED.to_owned()),
                    change_settings: Some(Who::Admins),
                    ..GroupSettings::default()
                },
            )
            .await,
        GroupChange::Done
    );
    let renamed = eventually(
        "Ben received the renamed, admin-controlled group",
        || async {
            info(&ben.core, &ben_chat)
                .await
                .filter(|row| row.name == RENAMED && row.change_settings == Who::Admins)
        },
    )
    .await;
    assert_eq!(renamed.group_photo.as_deref(), Some(PHOTO));
    assert_eq!(
        ben.core.set_group_photo(&ben_chat, None).await,
        GroupChange::NotAllowed
    );

    let cy = make_account(&cell, "Cy").await;
    connect(&ann, &cy).await;
    let contact = reachable(&ann.core, "Cy").await;
    assert_eq!(
        ann.core.add_members(&ann_chat, &[contact]).await,
        GroupChange::Done
    );
    let cy_chat = eventually("Cy joined through a Welcome", || async {
        chat_named(&cy.core, RENAMED)
            .await
            .filter(|row| row.kind == ChatKind::Group && row.people == 3)
            .map(|row| row.id)
    })
    .await;
    assert_eq!(
        info(&cy.core, &cy_chat)
            .await
            .unwrap()
            .group_photo
            .as_deref(),
        Some(PHOTO)
    );

    assert_eq!(
        ann.core.set_group_photo(&ann_chat, None).await,
        GroupChange::Done
    );
    for (core, chat) in [
        (&ann.core, &ann_chat),
        (&ben.core, &ben_chat),
        (&cy.core, &cy_chat),
    ] {
        let cleared = eventually("the clear commit reached this device", || async {
            info(core, chat)
                .await
                .filter(|row| row.group_photo.is_none())
        })
        .await;
        assert_eq!(cleared.name, RENAMED);
        assert_eq!(cleared.change_settings, Who::Admins);
        assert_eq!(cleared.people, 3);
    }
}

#[tokio::test]
async fn group_photo_is_disabled_when_the_cell_has_no_media() {
    let cell = Cell::start_with(&[("FLARE_MEDIA", "off")]).await;
    let (ann, chat, _, _) = room(&cell).await;
    assert!(matches!(
        ann.core.server_info().await,
        ServerInfo::Known { media: false, .. }
    ));
    assert_eq!(
        ann.core
            .set_group_photo(&chat, Some(PHOTO.to_owned()))
            .await,
        GroupChange::NotAllowed
    );
    assert_eq!(
        ann.core
            .set_group_settings(
                &chat,
                GroupSettings {
                    photo: Some(Some(PHOTO.to_owned())),
                    ..GroupSettings::default()
                }
            )
            .await,
        GroupChange::NotAllowed
    );
}
