//! Post permissions and reactions are distinct (envelopes.md E4; wireframes 11.6–11.7).

use super::*;
use flare_core::outcome::React;

#[tokio::test]
async fn only_admins_post_where_admins_post() {
    let cell = Cell::start().await;
    let g = Crew::launch(&cell).await;
    assert_eq!(
        g.ann
            .core
            .set_group_settings(
                &g.ann_group,
                GroupSettings {
                    send_messages: Some(Who::Admins),
                    ..GroupSettings::default()
                }
            )
            .await,
        GroupChange::Done
    );
    eventually("Ben's composer is admin-only", || async {
        summary(&g.ben.core, &g.ben_group)
            .await
            .filter(|row| row.composer == Composer::AdminsOnly)
    })
    .await;
    assert_eq!(
        summary(&g.ann.core, &g.ann_group).await.unwrap().composer,
        Composer::Open
    );
    assert_eq!(
        g.ben.core.send(&g.ben_group, "unauthorized".into()).await,
        Send::NotAllowed
    );
    send(&g.ann.core, &g.ann_group, "Members can still react").await;
    let target = eventually("Ben sees the admin's text", || async {
        let Messages::Ok { messages, .. } = g.ben.core.messages(&g.ben_group, None, None).await
        else {
            return None;
        };
        messages
            .into_iter()
            .find(|message| message.text == "Members can still react")
    })
    .await;
    assert!(matches!(
        g.ben.core.react(&g.ben_group, &target.id, Some("👍")).await,
        React::Ok { .. }
    ));
    eventually("Ann sees the non-admin reaction", || async {
        let Messages::Ok { messages, .. } = g.ann.core.messages(&g.ann_group, None, None).await
        else {
            return None;
        };
        messages
            .iter()
            .any(|message| {
                message.id == target.id
                    && message.reactions.iter().any(|reaction| {
                        reaction.emoji == "👍" && reaction.count == 1 && !reaction.mine
                    })
            })
            .then_some(())
    })
    .await;
}
