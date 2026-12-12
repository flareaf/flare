//! Profiles and advisory handle checks against a disposable cell
//! (ARCHITECTURE.md D3, D5, §7; docs/guidelines/text.md T1; keys.md K6).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::time::Duration;

use flare_core::Core;
use flare_core::outcome::{
    AccountState, CheckHandle, Composer, CreateGroup, DropHandle, GroupChange, GroupInfoResult,
    GroupSettings, ProfileResult, Send, SetProfile, TakeHandle, Who,
};
use support::devices::{link_device, link_install};
use support::people::{chat_named, connect, make_account};
use support::{Cell, Device, eventually};
use tokio::time::{Instant, sleep_until};

fn profile(name: &str, handle: Option<&str>) -> ProfileResult {
    ProfileResult::Ok {
        name: name.to_owned(),
        handle: handle.map(str::to_owned),
        photo_stamp: None,
    }
}

#[tokio::test]
async fn a_new_name_reaches_every_chat() {
    let cell = Cell::start().await;
    let ana = make_account(&cell, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    let cy = make_account(&cell, "Cy").await;
    let (_, ben_chat) = connect(&ana, &ben).await;
    let (_, cy_chat) = connect(&ana, &cy).await;
    let laptop = link_device(&cell, &ana, "Laptop").await;
    assert_eq!(laptop.core.profile().await, profile("Ana", None));

    assert_eq!(ana.core.set_profile("  Ana\tB  ").await, SetProfile::Saved);
    assert_eq!(ana.core.profile().await, profile("Ana B", None));
    for (peer, id) in [(&ben, ben_chat), (&cy, cy_chat)] {
        eventually("the contact sees Ana B on the same chat", || async {
            chat_named(&peer.core, "Ana B")
                .await
                .filter(|chat| chat.id == id)
        })
        .await;
    }
    eventually("the linked device names the account Ana B", || async {
        (laptop.core.profile().await == profile("Ana B", None)).then_some(())
    })
    .await;
}

#[tokio::test]
async fn an_empty_name_is_refused() {
    let cell = Cell::start().await;
    let ana = make_account(&cell, "Ana").await;
    assert_eq!(ana.core.set_profile(" \t  ").await, SetProfile::InvalidName);
    assert_eq!(ana.core.profile().await, profile("Ana", None));
}

#[tokio::test]
async fn a_free_handle_is_free_before_sign_up() {
    let cell = Cell::start().await;
    let settled = Instant::now() + Duration::from_secs(10);
    let device = Device::new(&cell.addr);
    let (unsigned, _) = device.open();
    assert_eq!(unsigned.check_handle("ab").await, CheckHandle::Invalid);
    assert_eq!(
        unsigned.check_handle("@ben/other").await,
        CheckHandle::Invalid
    );
    assert_eq!(unsigned.check_handle("ben").await, CheckHandle::Free);
    assert_eq!(unsigned.profile().await, ProfileResult::Failed);

    let ben = make_account(&cell, "Ben").await;
    sleep_until(settled).await;
    assert_eq!(
        ben.core.take_handle("  @BEN  ").await,
        TakeHandle::Taken {
            handle: "ben".to_owned()
        }
    );
    let binding_settled = Instant::now() + Duration::from_secs(10);
    assert_eq!(ben.core.profile().await, profile("Ben", Some("ben")));
    sleep_until(binding_settled).await;
    assert_eq!(unsigned.check_handle("  @BEN  ").await, CheckHandle::Taken);
    assert_eq!(unsigned.account().await, AccountState::None);
    assert_eq!(ben.core.drop_handle().await, DropHandle::Dropped);
    assert_eq!(ben.core.profile().await, profile("Ben", None));
}

#[tokio::test]
async fn a_profile_is_housekeeping_even_where_only_admins_can_post() {
    let cell = Cell::start().await;
    let ana = make_account(&cell, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    connect(&ana, &ben).await;
    let contact = eventually("Ben is a reachable candidate", || async {
        let flare_core::outcome::Contacts::Ok { contacts } = ana.core.contacts().await else {
            return None;
        };
        contacts
            .into_iter()
            .find(|row| row.reachable)
            .map(|row| row.id)
    })
    .await;
    let CreateGroup::Started { chat_id } = ana.core.create_group("Room", &[contact], false).await
    else {
        panic!("Ana creates the room");
    };
    let joined = eventually("Ben joins the room", || chat_named(&ben.core, "Room")).await;
    let member_id = eventually("Ana sees Ben's first profile", || {
        member_named(&ana.core, &chat_id, "Ben")
    })
    .await;
    assert_eq!(
        ana.core
            .set_group_settings(
                &chat_id,
                GroupSettings {
                    send_messages: Some(Who::Admins),
                    ..GroupSettings::default()
                },
            )
            .await,
        GroupChange::Done
    );
    eventually("Ben cannot post in the room", || async {
        chat_named(&ben.core, "Room")
            .await
            .filter(|chat| chat.composer == Composer::AdminsOnly)
    })
    .await;
    assert_eq!(
        ben.core.send(&joined.id, "a text".into()).await,
        Send::NotAllowed
    );
    assert_eq!(ben.core.set_profile("Ben B").await, SetProfile::Saved);
    let updated = eventually("Ana sees Ben's changed profile in the room", || {
        member_named(&ana.core, &chat_id, "Ben B")
    })
    .await;
    assert_eq!(updated, member_id);
}

async fn member_named(core: &Core, chat: &str, name: &str) -> Option<String> {
    let GroupInfoResult::Ok { info } = core.group_info(chat).await else {
        return None;
    };
    info.members
        .into_iter()
        .find(|member| member.name.as_deref() == Some(name))
        .map(|member| member.id)
}

#[tokio::test]
async fn an_edit_before_the_own_welcome_survives_a_stale_sibling_profile() {
    let cell = Cell::start().await;
    let phone = make_account(&cell, "Ana").await;
    let laptop = Device::new(&cell.addr);
    link_install(&laptop, &phone, "Laptop").await;
    let (offline, _) = laptop.open();
    assert_eq!(
        phone.core.set_profile("Ana Before").await,
        SetProfile::Saved
    );
    // Their wall-clock stamps must be distinct; neither device processed
    // the other's edit yet, so these are independent writers.
    tokio::time::sleep(Duration::from_millis(2)).await;
    assert_eq!(offline.set_profile("Ana After").await, SetProfile::Saved);
    drop(offline);

    let laptop = laptop.start();
    eventually("the phone receives the laptop's pending edit", || async {
        (phone.core.profile().await == profile("Ana After", None)).then_some(())
    })
    .await;
    // A later own-group message acts as a delivery barrier for the earlier
    // snapshot and queued rename without relying on a mailbox sleep.
    assert_eq!(
        phone.core.set_shared_setting("profile_test", "seen").await,
        Ok(())
    );
    eventually(
        "the laptop drains through the phone's later own application",
        || async {
            (laptop.core.shared_setting("profile_test").await == Ok(Some("seen".into())))
                .then_some(())
        },
    )
    .await;
    assert_eq!(laptop.core.profile().await, profile("Ana After", None));
}
