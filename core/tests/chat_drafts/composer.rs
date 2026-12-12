//! A draft's commit passes the composer's native gates again and resolves
//! its picks in the chat as it is then: a closed composer keeps the draft
//! unsent, and only a pick whose name still stands mentions anyone
//! (docs/guidelines/app.md F3; text.md T1, T3; wireframe Q18).

use flare_core::Core;
use flare_core::outcome::{
    CommitDraft, Composer, Contacts, CreateGroup, DraftMention, GroupChange, GroupInfoResult,
    GroupSettings, MessageState, ReviseText, Who,
};

use super::{arrived, draft, keep_with, summaries};
use crate::support::people::{chat_named, connect, make_account};
use crate::support::{Cell, eventually};

const ROOM: &str = "Fixture room";
const NAMED: &str = "@Ana and @Cy, are you in?";

pub(super) async fn member(core: &Core, chat: &str, name: &str) -> String {
    eventually(&format!("the roster shows {name}"), || async {
        let GroupInfoResult::Ok { info } = core.group_info(chat).await else {
            return None;
        };
        info.members
            .into_iter()
            .find(|member| member.name.as_deref() == Some(name))
            .map(|member| member.id)
    })
    .await
}

async fn composer_is(core: &Core, chat: &str, composer: Composer) {
    eventually(&format!("the composer is {composer:?}"), || async {
        summaries(core)
            .await
            .into_iter()
            .find(|row| row.id == chat && row.composer == composer)
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_closed_composer_keeps_the_draft_and_a_commit_resolves_picks_again() {
    let cell = Cell::start().await;
    let ana = make_account(&cell, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    connect(&ana, &ben).await;
    let contact = eventually("Ben is reachable", || async {
        let Contacts::Ok { contacts } = ana.core.contacts().await else {
            return None;
        };
        contacts
            .into_iter()
            .find(|row| row.reachable)
            .map(|row| row.id)
    })
    .await;
    let CreateGroup::Started { chat_id: room } =
        ana.core.create_group(ROOM, &[contact], false).await
    else {
        panic!("Ana creates the room");
    };
    let ben_room = eventually("Ben joins the room", || chat_named(&ben.core, ROOM))
        .await
        .id;
    let ana_id = member(&ben.core, &ben_room, "Ana").await;
    // Ana is picked where she stands; the second pick is no member here.
    let picks = [
        DraftMention {
            id: ana_id,
            name: "Ana".into(),
            start: 0,
            marks: None,
        },
        DraftMention {
            id: "not-a-member".into(),
            name: "Cy".into(),
            start: 9,
            marks: None,
        },
    ];
    let revision = keep_with(&ben.core, &ben_room, 0, NAMED, &picks, None).await;

    let only_admins = GroupSettings {
        send_messages: Some(Who::Admins),
        ..GroupSettings::default()
    };
    assert_eq!(
        ana.core.set_group_settings(&room, only_admins).await,
        GroupChange::Done
    );
    composer_is(&ben.core, &ben_room, Composer::AdminsOnly).await;
    assert_eq!(
        ben.core.commit_chat_draft(&ben_room, revision).await,
        CommitDraft::NotAllowed
    );
    assert_eq!(
        ben.core
            .revise_failed_text(&ben_room, "AAAAAAAAAAAAAAAAAAAAAA", 1, "new", None, &[])
            .await,
        ReviseText::NotAllowed
    );
    let kept = draft(&ben.core, &ben_room).await;
    assert_eq!((kept.revision, kept.text.as_str()), (revision, NAMED));
    assert_eq!(kept.mentions, picks);

    let everyone = GroupSettings {
        send_messages: Some(Who::Everyone),
        ..GroupSettings::default()
    };
    assert_eq!(
        ana.core.set_group_settings(&room, everyone).await,
        GroupChange::Done
    );
    composer_is(&ben.core, &ben_room, Composer::Open).await;
    assert!(matches!(
        ben.core.commit_chat_draft(&ben_room, revision).await,
        CommitDraft::Queued { .. }
    ));
    let heard = arrived(&ana.core, &room, NAMED, MessageState::Received).await;
    assert!(
        heard.mentions_me,
        "Ana's pick still stood and she is a member"
    );
    let unknown = ben.core.load_draft("not-a-chat").await;
    assert_eq!(unknown, flare_core::outcome::LoadDraft::NotFound);
}
