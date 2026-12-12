//! Run a stale device's real outbox through a cell after another epoch wins
//! (docs/guidelines/delivery.md D15–D17; milestone F1, G5 and G12).

use super::support::proxy::Proxy;
use super::*;
use flare_core::outcome::{ChangeKind, MyPermissions};

struct Pair {
    ann: Running,
    ben: Running,
    ben_device: Device,
    ann_direct: String,
    ben_direct: String,
    ann_group: String,
    ben_group: String,
}

impl Pair {
    async fn new(cell: &Cell) -> Self {
        let ann = support::people::make_account(cell, "Ann").await;
        let ben_device = Device::new(&cell.addr);
        let ben = ben_device.start();
        create_account(&ben.core, "Ben").await;
        let (ann_direct, ben_direct) = connect(&ann, &ben).await;
        let id = reachable(&ann.core, "Ben").await;
        let ann_group = create(&ann.core, "Launch crew", &[id], false).await;
        let ben_group = joined(&ben.core, "Launch crew", 2).await.id;
        Self {
            ann,
            ben,
            ben_device,
            ann_direct,
            ben_direct,
            ann_group,
            ben_group,
        }
    }
}

#[tokio::test]
async fn the_creator_removes_a_member() {
    let cell = Cell::start().await;
    let ann = support::people::make_account(&cell, "Ann").await;
    let ben = support::people::make_account(&cell, "Ben").await;
    let mut cy_device = Device::new(&cell.addr);
    let cy = cy_device.start();
    create_account(&cy.core, "Cy").await;
    connect(&ann, &ben).await;
    let (ann_direct, cy_direct) = connect(&ann, &cy).await;
    let ben_id = reachable(&ann.core, "Ben").await;
    let cy_id = reachable(&ann.core, "Cy").await;
    let ann_group = create(&ann.core, "Launch crew", &[ben_id, cy_id.clone()], false).await;
    joined(&ann.core, "Launch crew", 3).await;
    let ben_group = joined(&ben.core, "Launch crew", 3).await.id;
    member_named(&ben.core, &ben_group, "Cy").await;
    let cy_group = joined(&cy.core, "Launch crew", 3).await.id;
    cy.stop().await;
    let (offline, _) = cy_device.open();
    send(&offline, &cy_group, "doomed group text").await;
    send(&offline, &cy_direct, "unrelated 1:1 survives").await;
    drop(offline);

    assert_eq!(
        ann.core.remove_members(&ann_group, &[cy_id]).await,
        GroupChange::Done
    );
    for (peer, chat) in [(&ann, &ann_group), (&ben, &ben_group)] {
        joined(&peer.core, "Launch crew", 2).await;
        assert!(timeline(&peer.core, chat).await.iter().any(|m| matches!(m.system.as_deref(),
            Some(SystemLine::MemberRemoved { members, .. }) if members.iter().any(|m| m.name.as_deref() == Some("Cy")))));
    }

    let proxy = Proxy::start(cell.port).await;
    cy_device.addr.base = proxy.base.clone();
    let cy = cy_device.start();
    has_message(
        &cy.core,
        &cy_group,
        "doomed group text",
        MessageState::Failed,
    )
    .await;
    has_message(
        &ann.core,
        &ann_direct,
        "unrelated 1:1 survives",
        MessageState::Received,
    )
    .await;
    assert!(
        proxy
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|seen| seen.status.contains(" 409 ")
                && seen.request.contains("/messages")
                && seen.body.contains("group_moved_on"))
    );
    assert_eq!(
        summary(&cy.core, &cy_group).await.unwrap().state,
        ChatState::Removed
    );
    assert_eq!(info(&cy.core, &cy_group).await.me, MyPermissions::default());
    assert_eq!(
        cy.core.add_members(&cy_group, &[]).await,
        GroupChange::NotFound
    );
    assert_eq!(
        cy.core.send(&cy_group, "no longer a member".into()).await,
        Send::Removed
    );
    assert!(
        !timeline(&ann.core, &ann_group)
            .await
            .iter()
            .any(|m| m.text == "doomed group text")
    );
}

#[tokio::test]
async fn a_lost_race_against_admins_only_fails_the_add_alone() {
    stale_add(false).await;
}

#[tokio::test]
async fn a_lost_race_against_sensitive_promotion_refuses_the_add() {
    stale_add(true).await;
}

async fn stale_add(sensitive: bool) {
    let cell = Cell::start().await;
    let Pair {
        ann,
        ben,
        mut ben_device,
        ann_direct,
        ben_direct,
        ann_group,
        ben_group,
    } = Pair::new(&cell).await;
    let dee = support::people::make_account(&cell, "Dee").await;
    connect(&ben, &dee).await;
    let dee_id = reachable(&ben.core, "Dee").await;
    let patch = if sensitive {
        let ben_id = reachable(&ann.core, "Ben").await;
        assert_eq!(
            ann.core.mark_verified(&ben_id, None).await,
            MarkVerified::Verified
        );
        GroupSettings {
            sensitive: Some(true),
            ..GroupSettings::default()
        }
    } else {
        GroupSettings {
            add_members: Some(Who::Admins),
            ..GroupSettings::default()
        }
    };

    ben.stop().await;
    // Claims are live, but this install cannot drain the winner until restarted.
    let (offline, _) = ben_device.open();
    assert_eq!(
        offline.add_members(&ben_group, &[dee_id]).await,
        GroupChange::Done
    );
    assert!(offline.sending(&ben_group).await);
    send(&offline, &ben_direct, "my 1:1 is independent").await;
    drop(offline);
    assert_eq!(
        ann.core.set_group_settings(&ann_group, patch).await,
        GroupChange::Done
    );
    eventually("Ann merged the winning settings", || async {
        let current = info(&ann.core, &ann_group).await;
        (current.sensitive || current.add_members == Who::Admins).then_some(())
    })
    .await;

    let proxy = Proxy::start(cell.port).await;
    ben_device.addr.base = proxy.base.clone();
    let ben = ben_device.start();
    let refused = if sensitive {
        SystemLine::Refused {
            code: "unverified".to_owned(),
            change: ChangeKind::Add,
        }
    } else {
        SystemLine::ChangeNotAllowed {
            change: ChangeKind::Add,
        }
    };
    eventually("stale add gets a policy line", || async {
        timeline(&ben.core, &ben_group)
            .await
            .into_iter()
            .any(|m| m.system.as_deref() == Some(&refused))
            .then_some(())
    })
    .await;
    has_message(
        &ann.core,
        &ann_direct,
        "my 1:1 is independent",
        MessageState::Received,
    )
    .await;
    assert!(
        proxy
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|seen| seen.status.contains(" 409 ")
                && seen.request.contains("/commits")
                && seen.body.contains("epoch_moved_on"))
    );
    assert_eq!(info(&ben.core, &ben_group).await.people, 2);
    assert!(chat_named(&dee.core, "Launch crew").await.is_none());
}

#[tokio::test]
async fn a_stale_rename_preserves_the_winning_permission_change() {
    let cell = Cell::start().await;
    let Pair {
        ann,
        ben,
        mut ben_device,
        ann_group,
        ben_group,
        ..
    } = Pair::new(&cell).await;
    joined(&ann.core, "Launch crew", 2).await;
    // Otherwise the queued profile can take the epoch refusal first and
    // apply Ann's commit before the offline settings commit is built.
    eventually(
        "Ben's Welcome profile is sent before going offline",
        || async { (!ben.core.sending(&ben_group).await).then_some(()) },
    )
    .await;
    ben.stop().await;
    let (offline, _) = ben_device.open();
    assert_eq!(
        offline
            .set_group_settings(
                &ben_group,
                GroupSettings {
                    name: Some("Launch day".to_owned()),
                    ..GroupSettings::default()
                }
            )
            .await,
        GroupChange::Done
    );
    drop(offline);
    assert_eq!(
        ann.core
            .set_group_settings(
                &ann_group,
                GroupSettings {
                    add_members: Some(Who::Admins),
                    ..GroupSettings::default()
                }
            )
            .await,
        GroupChange::Done
    );
    eventually(
        "Ann changed the permission before Ben reconnects",
        || async { (info(&ann.core, &ann_group).await.add_members == Who::Admins).then_some(()) },
    )
    .await;

    let proxy = Proxy::start(cell.port).await;
    ben_device.addr.base = proxy.base.clone();
    let ben = ben_device.start();
    for (peer, chat) in [(&ann, &ann_group), (&ben, &ben_group)] {
        joined(&peer.core, "Launch day", 2).await;
        assert_eq!(info(&peer.core, chat).await.add_members, Who::Admins);
    }
    let seen = proxy.seen.lock().unwrap();
    assert!(
        seen.iter().any(|entry| entry.status.contains(" 409 ")
            && entry.request.contains("/commits")
            && entry.body.contains("epoch_moved_on")),
        "Ben must submit the stale commit before applying the winner; observed request/status pairs: {:?}",
        seen.iter()
            .map(|entry| (&entry.request, &entry.status))
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn different_admin_changes_survive_a_stale_epoch() {
    let cell = Cell::start().await;
    let Pair {
        ann,
        ben,
        mut ben_device,
        ann_group,
        ben_group,
        ..
    } = Pair::new(&cell).await;
    let cy = support::people::make_account(&cell, "Cy").await;
    connect(&ann, &cy).await;
    let cy_id = reachable(&ann.core, "Cy").await;
    assert_eq!(
        ann.core.add_members(&ann_group, &[cy_id]).await,
        GroupChange::Done
    );
    joined(&ann.core, "Launch crew", 3).await;
    joined(&ben.core, "Launch crew", 3).await;
    let cy_group = joined(&cy.core, "Launch crew", 3).await.id;
    let ann_id = member_named(&ben.core, &ben_group, "Ann").await;
    let cy_id = member_named(&ben.core, &ben_group, "Cy").await;
    let ben_id = member_named(&ann.core, &ann_group, "Ben").await;
    assert_eq!(
        ann.core
            .set_group_settings(
                &ann_group,
                GroupSettings {
                    admin_changes: Some([(ben_id.clone(), true)].into()),
                    ..GroupSettings::default()
                }
            )
            .await,
        GroupChange::Done
    );
    eventually("Ben can manage roles", || async {
        info(&ben.core, &ben_group).await.me.admin.then_some(())
    })
    .await;
    ben.stop().await;
    let (offline, _) = ben_device.open();
    assert_eq!(
        offline
            .set_group_settings(
                &ben_group,
                GroupSettings {
                    admin_changes: Some([(cy_id.clone(), true)].into()),
                    ..GroupSettings::default()
                }
            )
            .await,
        GroupChange::Done
    );
    drop(offline);
    assert_eq!(
        ann.core
            .set_group_settings(
                &ann_group,
                GroupSettings {
                    admin_changes: Some([(ann_id.clone(), false)].into()),
                    ..GroupSettings::default()
                }
            )
            .await,
        GroupChange::Done
    );
    eventually("Ann demoted herself before Ben reconnects", || async {
        (!info(&ann.core, &ann_group).await.me.admin).then_some(())
    })
    .await;
    let proxy = Proxy::start(cell.port).await;
    ben_device.addr.base = proxy.base.clone();
    let ben = ben_device.start();
    for (peer, chat) in [(&ann, &ann_group), (&ben, &ben_group), (&cy, &cy_group)] {
        eventually("both relative role changes survived", || async {
            let latest = info(&peer.core, chat).await;
            let admins: std::collections::BTreeSet<_> = latest
                .members
                .iter()
                .filter(|member| member.admin)
                .map(|member| member.id.as_str())
                .collect();
            (admins == [ben_id.as_str(), cy_id.as_str()].into()).then_some(())
        })
        .await;
    }
    assert!(
        proxy
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|seen| seen.status.contains(" 409 ")
                && seen.request.contains("/commits")
                && seen.body.contains("epoch_moved_on"))
    );
}
