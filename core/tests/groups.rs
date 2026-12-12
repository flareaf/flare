//! Three clients create, talk, rename, add, remove and leave a group
//! against a real cell (milestone F1; docs/guidelines/delivery.md D15–D17,
//! docs/guidelines/app.md F3, F5; docs/guidelines/envelopes.md E3).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "groups/hold_claim.rs"]
mod hold_claim;
#[path = "groups/posting.rs"]
mod posting;
#[path = "groups/profiles.rs"]
mod profiles;
#[path = "groups/races.rs"]
mod races;
mod support;
#[path = "groups/verification.rs"]
mod verification;

use flare_core::Core;
use flare_core::outcome::{
    Accept, Candidate, Candidates, ChatKind, ChatState, ChatSummary, Chats, Composer, Contacts,
    CreateGroup, GroupChange, GroupInfo, GroupInfoResult, GroupSettings, MarkVerified, Message,
    MessageState, Messages, Send, SystemLine, Verification, Who,
};
use support::people::{chat_named, connect, create_account, has_message, invite_link, send};
use support::{Cell, Device, Running, eventually};

struct Crew {
    ann: Running,
    ben: Running,
    cy: Running,
    ann_group: String,
    ben_group: String,
    cy_group: String,
}

impl Crew {
    async fn launch(cell: &Cell) -> Self {
        let ann = support::people::make_account(cell, "Ann").await;
        let ben = support::people::make_account(cell, "Ben").await;
        let cy = support::people::make_account(cell, "Cy").await;
        connect(&ann, &ben).await;
        connect(&ann, &cy).await;
        let ben_id = reachable(&ann.core, "Ben").await;
        let cy_id = reachable(&ann.core, "Cy").await;
        let ann_group = create(&ann.core, "Launch crew", &[ben_id, cy_id], false).await;
        let ben_group = joined(&ben.core, "Launch crew", 3).await.id;
        let cy_group = joined(&cy.core, "Launch crew", 3).await.id;
        joined(&ann.core, "Launch crew", 3).await;
        Self {
            ann,
            ben,
            cy,
            ann_group,
            ben_group,
            cy_group,
        }
    }
}

async fn reachable(core: &Core, name: &str) -> String {
    eventually(&format!("{name} has reach"), || async {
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

async fn create(core: &Core, name: &str, ids: &[String], sensitive: bool) -> String {
    let outcome = core.create_group(name, ids, sensitive).await;
    let CreateGroup::Started { chat_id } = outcome else {
        panic!("could not make group: {outcome:?}");
    };
    chat_id
}

async fn joined(core: &Core, name: &str, people: u32) -> ChatSummary {
    eventually(&format!("{name} with {people} people"), || async {
        chat_named(core, name)
            .await
            .filter(|row| row.kind == ChatKind::Group && row.people == people)
    })
    .await
}

async fn summary(core: &Core, id: &str) -> Option<ChatSummary> {
    match core.chats().await {
        Chats::Ok { chats } => chats.into_iter().find(|chat| chat.id == id),
        _ => None,
    }
}

async fn info(core: &Core, id: &str) -> GroupInfo {
    match core.group_info(id).await {
        GroupInfoResult::Ok { info } => info,
        outcome => panic!("no group info: {outcome:?}"),
    }
}

async fn timeline(core: &Core, id: &str) -> Vec<Message> {
    match core.messages(id, None, None).await {
        Messages::Ok { messages, .. } => messages,
        outcome => panic!("no group messages: {outcome:?}"),
    }
}

async fn member_named(core: &Core, chat_id: &str, name: &str) -> String {
    eventually(&format!("member is named {name}"), || async {
        info(core, chat_id)
            .await
            .members
            .into_iter()
            .find(|row| row.name.as_deref() == Some(name))
            .map(|row| row.id)
    })
    .await
}

async fn candidate(core: &Core, group: Option<&str>, id: &str) -> Candidate {
    match core.group_candidates(group).await {
        Candidates::Ok { candidates } => candidates
            .into_iter()
            .find(|row| row.contact_id == id)
            .expect("listed candidate"),
        outcome => panic!("no group candidates: {outcome:?}"),
    }
}

#[tokio::test]
async fn three_make_a_group_and_talk() {
    let cell = Cell::start().await;
    let g = Crew::launch(&cell).await;
    assert!(
        timeline(&g.ben.core, &g.ben_group).await.is_empty(),
        "a Welcome is not a synthetic membership change"
    );
    for (peer, chat) in [(&g.ben, &g.ben_group), (&g.cy, &g.cy_group)] {
        member_named(&peer.core, chat, "Ann").await;
    }
    member_named(&g.ann.core, &g.ann_group, "Ben").await;
    send(&g.ann.core, &g.ann_group, "hello crew").await;
    for (peer, chat) in [(&g.ben, &g.ben_group), (&g.cy, &g.cy_group)] {
        has_message(&peer.core, chat, "hello crew", MessageState::Received).await;
        let messages = timeline(&peer.core, chat).await;
        let received = messages.iter().find(|m| m.text == "hello crew").unwrap();
        assert_eq!(
            received
                .sender
                .as_ref()
                .and_then(|sender| sender.name.as_deref()),
            Some("Ann")
        );
    }
    send(&g.ben.core, &g.ben_group, "hi Ann").await;
    has_message(&g.ann.core, &g.ann_group, "hi Ann", MessageState::Received).await;
    let messages = timeline(&g.ann.core, &g.ann_group).await;
    let reply = messages.iter().find(|m| m.text == "hi Ann").unwrap();
    assert_eq!(
        reply
            .sender
            .as_ref()
            .and_then(|sender| sender.name.as_deref()),
        Some("Ben")
    );
}

#[tokio::test]
async fn a_member_renames_and_everyone_sees_it() {
    let cell = Cell::start().await;
    let g = Crew::launch(&cell).await;
    assert_eq!(
        g.ben
            .core
            .set_group_settings(
                &g.ben_group,
                GroupSettings {
                    name: Some("  Launch\tday  ".to_owned()),
                    ..GroupSettings::default()
                }
            )
            .await,
        GroupChange::Done
    );
    for (peer, chat, author) in [
        (&g.ann, &g.ann_group, Some("Ben")),
        (&g.ben, &g.ben_group, None),
        (&g.cy, &g.cy_group, Some("Ben")),
    ] {
        joined(&peer.core, "Launch day", 3).await;
        eventually("the rename is attributed to Ben", || async {
            timeline(&peer.core, chat)
                .await
                .into_iter()
                .any(|m| match m.system.as_deref() {
                    Some(SystemLine::GroupRenamed { by, name }) => {
                        name == "Launch day"
                            && match (author, by.as_ref()) {
                                (None, None) => true,
                                (Some(author), Some(by)) => by.name.as_deref() == Some(author),
                                _ => false,
                            }
                    }
                    _ => false,
                })
                .then_some(())
        })
        .await;
    }
}

#[tokio::test]
async fn a_member_leaves_and_another_commits_it() {
    let cell = Cell::start().await;
    let g = Crew::launch(&cell).await;
    member_named(&g.cy.core, &g.cy_group, "Ben").await;
    assert_eq!(
        g.ben.core.leave_group(&g.ben_group).await,
        GroupChange::Pending
    );
    eventually("Ben's group is removed", || async {
        summary(&g.ben.core, &g.ben_group)
            .await
            .filter(|row| row.state == ChatState::Removed)
    })
    .await;
    for (peer, chat) in [(&g.ann, &g.ann_group), (&g.cy, &g.cy_group)] {
        joined(&peer.core, "Launch crew", 2).await;
        assert!(
            timeline(&peer.core, chat)
                .await
                .iter()
                .any(|m| matches!(m.system.as_deref(),
            Some(SystemLine::MemberLeft { member }) if member.name.as_deref() == Some("Ben")))
        );
    }
}

#[tokio::test]
async fn adds_need_permission_where_admins_add() {
    let cell = Cell::start().await;
    let g = Crew::launch(&cell).await;
    let dee = support::people::make_account(&cell, "Dee").await;
    connect(&g.ben, &dee).await;
    let dee = reachable(&g.ben.core, "Dee").await;
    assert_eq!(
        g.ann
            .core
            .set_group_settings(
                &g.ann_group,
                GroupSettings {
                    add_members: Some(Who::Admins),
                    ..GroupSettings::default()
                }
            )
            .await,
        GroupChange::Done
    );
    eventually("Ben cannot add anyone", || async {
        (!info(&g.ben.core, &g.ben_group).await.me.can_add).then_some(())
    })
    .await;
    assert_eq!(
        g.ben.core.add_members(&g.ben_group, &[dee]).await,
        GroupChange::NotAllowed
    );
}

#[tokio::test]
async fn a_member_without_a_reach_is_not_reachable() {
    let cell = Cell::start().await;
    let g = Crew::launch(&cell).await;
    let device = Device::new(&cell.addr);
    let dee = device.start();
    create_account(&dee.core, "Dee").await;
    let link = invite_link(&dee.core, false).await;
    drop(dee);
    let Accept::Started { chat_id } = g.ann.core.accept(&link).await else {
        panic!("Ann meets Dee");
    };
    let dee = eventually("Dee is a contact without reach", || async {
        let Contacts::Ok { contacts } = g.ann.core.contacts().await else {
            return None;
        };
        contacts
            .into_iter()
            .find(|row| row.chat_id.as_deref() == Some(chat_id.as_str()) && !row.reachable)
            .map(|row| row.id)
    })
    .await;
    assert!(
        !candidate(&g.ann.core, Some(&g.ann_group), &dee)
            .await
            .reachable
    );
    assert!(matches!(
        g.ann
            .core
            .add_members(&g.ann_group, std::slice::from_ref(&dee))
            .await,
        GroupChange::NotReachable { .. }
    ));
    let dee_run = device.start();
    assert_eq!(reachable(&g.ann.core, "Dee").await, dee);
    assert_eq!(
        g.ann.core.add_members(&g.ann_group, &[dee]).await,
        GroupChange::Done
    );
    joined(&dee_run.core, "Launch crew", 4).await;
}

#[tokio::test]
async fn a_group_member_can_still_start_a_chat() {
    let cell = Cell::start().await;
    let g = Crew::launch(&cell).await;
    let link = invite_link(&g.cy.core, false).await;
    let Accept::Started { chat_id } = g.ben.core.accept(&link).await else {
        panic!("Ben starts a person chat with Cy");
    };
    assert_ne!(chat_id, g.ben_group);
    assert_eq!(
        summary(&g.ben.core, &chat_id).await.unwrap().kind,
        ChatKind::Person
    );
}

#[tokio::test]
async fn an_empty_rename_is_refused() {
    let cell = Cell::start().await;
    let g = Crew::launch(&cell).await;
    assert_eq!(
        g.ann
            .core
            .set_group_settings(
                &g.ann_group,
                GroupSettings {
                    name: Some("  \u{200b} \n".to_owned()),
                    ..GroupSettings::default()
                }
            )
            .await,
        GroupChange::InvalidName
    );
    assert_eq!(info(&g.ann.core, &g.ann_group).await.name, "Launch crew");
}
