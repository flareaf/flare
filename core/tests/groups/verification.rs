//! Safety verification is local and checked before a claim or promotion
//! (ARCHITECTURE.md §4; docs/guidelines/envelopes.md E3; wireframes 4.2–4.4).

use super::*;

#[tokio::test]
async fn a_sensitive_group_refuses_an_unverified_contact() {
    let cell = Cell::start().await;
    let g = Crew::launch(&cell).await;
    let ben = reachable(&g.ann.core, "Ben").await;
    let cy = reachable(&g.ann.core, "Cy").await;
    let unverified = vec!["Ben".to_owned()];
    assert_eq!(
        g.ann
            .core
            .create_group("Sensitive", std::slice::from_ref(&ben), true)
            .await,
        CreateGroup::Unverified { names: unverified }
    );
    let before = candidate(&g.ann.core, Some(&g.ann_group), &ben).await;
    assert!(before.member && before.reachable);
    assert_eq!(before.groups_in_common, ["Launch crew"]);
    assert_eq!(before.talked_since, None);
    let direct = chat_named(&g.ann.core, "Ben").await.unwrap().id;
    send(&g.ann.core, &direct, "hello Ben").await;
    assert!(
        candidate(&g.ann.core, None, &ben)
            .await
            .talked_since
            .is_some()
    );
    assert_eq!(
        g.ann.core.mark_verified(&ben, None).await,
        MarkVerified::Verified
    );
    let group = create(&g.ann.core, "Sensitive", &[ben], true).await;
    joined(&g.ann.core, "Sensitive", 2).await;
    let names = vec!["Cy".to_owned()];
    assert_eq!(
        g.ann.core.add_members(&group, &[cy]).await,
        GroupChange::Unverified {
            names: names.clone()
        }
    );
    assert_eq!(
        g.ann
            .core
            .set_group_settings(
                &g.ann_group,
                GroupSettings {
                    sensitive: Some(true),
                    ..GroupSettings::default()
                }
            )
            .await,
        GroupChange::Unverified { names }
    );
}

#[tokio::test]
async fn group_info_shows_permissions_and_verification() {
    let cell = Cell::start().await;
    let g = Crew::launch(&cell).await;
    let ann = info(&g.ann.core, &g.ann_group).await;
    let ben = info(&g.ben.core, &g.ben_group).await;
    assert!(ann.me.admin && ann.me.can_manage_permissions);
    assert!(!ben.me.admin && ben.me.can_add && !ben.me.can_manage_permissions);
    assert!(
        ben.members
            .iter()
            .find(|member| member.me)
            .unwrap()
            .verification
            .is_none()
    );
    let cy_id = member_named(&g.ben.core, &g.ben_group, "Cy").await;
    assert!(
        info(&g.ben.core, &g.ben_group)
            .await
            .members
            .iter()
            .find(|row| row.id == cy_id)
            .unwrap()
            .verification
            .is_none()
    );
    let ben = reachable(&g.ann.core, "Ben").await;
    assert_eq!(
        g.ann.core.mark_verified(&ben, None).await,
        MarkVerified::Verified
    );
    let group = info(&g.ann.core, &g.ann_group).await;
    assert_eq!(
        group
            .members
            .iter()
            .find(|member| member.id == ben)
            .unwrap()
            .verification,
        Some(Verification::Verified)
    );
}

#[tokio::test]
async fn no_admins_can_recover_permissions() {
    let cell = Cell::start().await;
    let g = Crew::launch(&cell).await;
    let ann_id = member_named(&g.ben.core, &g.ben_group, "Ann").await;
    assert_eq!(
        g.ben
            .core
            .remove_members(&g.ben_group, std::slice::from_ref(&ann_id))
            .await,
        GroupChange::NotAllowed
    );
    assert_eq!(
        g.ann
            .core
            .set_group_settings(
                &g.ann_group,
                GroupSettings {
                    admin_changes: Some([(ann_id, false)].into()),
                    change_settings: Some(Who::Admins),
                    ..GroupSettings::default()
                }
            )
            .await,
        GroupChange::Done
    );
    let ben_id = eventually("an adminless group allows recovery", || async {
        let latest = info(&g.ben.core, &g.ben_group).await;
        (!latest.me.admin && latest.me.can_manage_permissions && latest.me.can_change_settings)
            .then(|| latest.members.into_iter().find(|row| row.me).unwrap().id)
    })
    .await;
    assert_eq!(
        g.ben
            .core
            .set_group_settings(
                &g.ben_group,
                GroupSettings {
                    admin_changes: Some([(ben_id, true)].into()),
                    ..GroupSettings::default()
                }
            )
            .await,
        GroupChange::Done
    );
    eventually("Ben is the new admin", || async {
        info(&g.ben.core, &g.ben_group).await.me.admin.then_some(())
    })
    .await;
}

#[tokio::test]
async fn role_changes_refuse_unknown_and_departed_members_atomically() {
    let cell = Cell::start().await;
    let g = Crew::launch(&cell).await;
    let ben = member_named(&g.ann.core, &g.ann_group, "Ben").await;
    let cy = member_named(&g.ann.core, &g.ann_group, "Cy").await;
    assert_eq!(
        g.ann
            .core
            .remove_members(&g.ann_group, std::slice::from_ref(&cy))
            .await,
        GroupChange::Done
    );
    joined(&g.ann.core, "Launch crew", 2).await;
    for id in ["unknown-member".to_owned(), cy] {
        for admin in [false, true] {
            assert_eq!(
                g.ann
                    .core
                    .set_group_settings(
                        &g.ann_group,
                        GroupSettings {
                            admin_changes: Some([(ben.clone(), true), (id.clone(), admin)].into()),
                            ..GroupSettings::default()
                        }
                    )
                    .await,
                GroupChange::NotFound
            );
            assert!(
                !info(&g.ann.core, &g.ann_group)
                    .await
                    .members
                    .iter()
                    .find(|member| member.id == ben)
                    .unwrap()
                    .admin
            );
        }
    }
}
