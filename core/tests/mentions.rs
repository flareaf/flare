//! Group mentions, the list's mention cue, linked-device notification
//! settings and a timed mute (wireframes Q18; ARCHITECTURE.md D5, §5;
//! docs/guidelines/envelopes.md E1; text.md T3; app.md F4).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use flare_core::outcome::{
    ChatState, ChatSummary, Contacts, CreateGroup, GroupInfoResult, MarkRead, Message, Messages,
    NotifyLevel, Send, SetMute, SetNotify,
};
use flare_core::{Core, Draft};
use support::devices::link_device;
use support::people::{chat_named, connect, make_account};
use support::{Cell, Running, eventually};

const GROUP: &str = "Launch crew";

struct Crew {
    ana: Running,
    ben: Running,
    cy: Running,
    ana_chat: String,
    ben_chat: String,
    cy_chat: String,
}

impl Crew {
    async fn launch(cell: &Cell) -> Self {
        let ana = make_account(cell, "Ana").await;
        let ben = make_account(cell, "Ben").await;
        let cy = make_account(cell, "Cy").await;
        connect(&ana, &ben).await;
        connect(&ana, &cy).await;
        let (ben_id, cy_id) = tokio::join!(reachable(&ana.core, "Ben"), reachable(&ana.core, "Cy"));
        let CreateGroup::Started { chat_id: ana_chat } =
            ana.core.create_group(GROUP, &[ben_id, cy_id], false).await
        else {
            panic!("Ana could not create the group");
        };
        let (_, ben_chat, cy_chat) =
            tokio::join!(joined(&ana.core), joined(&ben.core), joined(&cy.core),);
        Self {
            ana,
            ben,
            cy,
            ana_chat,
            ben_chat: ben_chat.id,
            cy_chat: cy_chat.id,
        }
    }
}

async fn reachable(core: &Core, name: &str) -> String {
    eventually(&format!("{name} is reachable"), || async {
        let Contacts::Ok { contacts } = core.contacts().await else {
            return None;
        };
        contacts
            .into_iter()
            .find(|contact| contact.reachable && contact.name.as_deref() == Some(name))
            .map(|contact| contact.id)
    })
    .await
}

async fn joined(core: &Core) -> ChatSummary {
    eventually("the device has joined Launch crew", || async {
        chat_named(core, GROUP)
            .await
            .filter(|chat| chat.state == ChatState::Active && chat.people == 3)
    })
    .await
}

async fn member_id(core: &Core, chat: &str, name: &str) -> String {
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

async fn send(core: &Core, chat: &str, text: &str, mention: String) -> String {
    post(
        core,
        chat,
        Draft {
            mentions: vec![mention],
            ..Draft::from(text)
        },
    )
    .await
}

async fn post(core: &Core, chat: &str, draft: Draft) -> String {
    let text = draft.text.clone();
    let Send::Queued { message } = core.send(chat, draft).await else {
        panic!("could not queue {text:?}");
    };
    message.id
}

async fn listed(core: &Core) -> ChatSummary {
    chat_named(core, GROUP)
        .await
        .expect("Launch crew is listed")
}

fn now_ms() -> u64 {
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    u64::try_from(elapsed.as_millis()).unwrap()
}

async fn delivered(core: &Core, chat: &str, id: &str) -> Message {
    eventually("the device received the specific message", || async {
        let Messages::Ok { messages, .. } = core.messages(chat, None, None).await else {
            return None;
        };
        messages.into_iter().find(|message| message.id == id)
    })
    .await
}

#[tokio::test]
async fn a_mention_marks_only_the_named_member() {
    let cell = Cell::start().await;
    let g = Crew::launch(&cell).await;
    let laptop = link_device(&cell, &g.ben, "Laptop").await;
    let laptop_chat = joined(&laptop.core).await.id;
    let ben = member_id(&g.ana.core, &g.ana_chat, "Ben").await;
    let id = send(&g.ana.core, &g.ana_chat, "@Ben and @Cy, launch?", ben).await;

    let (ben, sibling, cy) = tokio::join!(
        delivered(&g.ben.core, &g.ben_chat, &id),
        delivered(&laptop.core, &laptop_chat, &id),
        delivered(&g.cy.core, &g.cy_chat, &id),
    );
    assert!(ben.mentions_me);
    assert!(sibling.mentions_me);
    assert!(!cy.mentions_me);
}

#[tokio::test]
async fn an_unknown_member_id_is_dropped() {
    let cell = Cell::start().await;
    let g = Crew::launch(&cell).await;
    let text = "@Ben, lunch?";
    let id = send(
        &g.ana.core,
        &g.ana_chat,
        text,
        "AAAAAAAAAAAAAAAAAAAAAA".into(),
    )
    .await;

    let message = delivered(&g.ben.core, &g.ben_chat, &id).await;
    assert_eq!(message.text, text);
    assert!(!message.mentions_me);
}

#[tokio::test]
async fn my_own_message_never_mentions_me() {
    let cell = Cell::start().await;
    let g = Crew::launch(&cell).await;
    let laptop = link_device(&cell, &g.ana, "Laptop").await;
    let laptop_chat = joined(&laptop.core).await.id;
    let ana = member_id(&g.ana.core, &g.ana_chat, "Ana").await;
    let id = send(&g.ana.core, &g.ana_chat, "@Ana, launch reminder", ana).await;

    let sibling = delivered(&laptop.core, &laptop_chat, &id).await;
    assert!(sibling.mine);
    assert!(!sibling.mentions_me);
}

#[tokio::test]
async fn the_notification_level_syncs_to_my_other_device() {
    let cell = Cell::start().await;
    let g = Crew::launch(&cell).await;
    let laptop = link_device(&cell, &g.ana, "Laptop").await;
    let laptop_chat = joined(&laptop.core).await;
    assert_eq!(laptop_chat.notify, NotifyLevel::All);

    assert!(matches!(
        g.ana
            .core
            .set_notify(&g.ana_chat, NotifyLevel::Mentions)
            .await,
        SetNotify::Ok
    ));
    eventually("the linked device switches to mentions only", || async {
        chat_named(&laptop.core, GROUP)
            .await
            .filter(|chat| chat.id == laptop_chat.id && chat.notify == NotifyLevel::Mentions)
    })
    .await;
    assert_eq!(joined(&g.ben.core).await.notify, NotifyLevel::All);
}

#[tokio::test]
async fn a_typed_name_never_cues_and_reading_the_mention_clears_it() {
    let cell = Cell::start().await;
    let g = Crew::launch(&cell).await;
    let typed = post(&g.ana.core, &g.ana_chat, Draft::from("@Ben, by hand")).await;
    assert!(
        !delivered(&g.ben.core, &g.ben_chat, &typed)
            .await
            .mentions_me
    );
    assert!(!listed(&g.ben.core).await.unread_mention);

    let ben = member_id(&g.ana.core, &g.ana_chat, "Ben").await;
    let id = send(&g.ana.core, &g.ana_chat, "@Ben, launch?", ben).await;
    let (mention, cy) = tokio::join!(
        delivered(&g.ben.core, &g.ben_chat, &id),
        delivered(&g.cy.core, &g.cy_chat, &id),
    );
    assert!(mention.mentions_me && !cy.mentions_me);
    let cued = listed(&g.ben.core).await;
    assert!(cued.unread_mention);
    assert_eq!(cued.unread, 2);
    let others = listed(&g.cy.core).await;
    assert!(!others.unread_mention);
    assert_eq!(others.unread, 2);

    assert_eq!(
        g.ben
            .core
            .mark_seen(&g.ben_chat, &mention.id, &mention.cursor)
            .await,
        MarkRead::Ok
    );
    let read = listed(&g.ben.core).await;
    assert!(!read.unread_mention);
    assert_eq!(read.unread, 0);
}

#[tokio::test]
async fn a_timed_mute_quiets_alerts_until_its_deadline_and_nothing_else() {
    let cell = Cell::start().await;
    let g = Crew::launch(&cell).await;
    let heard = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&heard);
    g.ben.core.set_notifier(Box::new(move |notice| {
        sink.lock().unwrap().push(notice.body)
    }));
    let until = now_ms() + 4_000;
    assert_eq!(
        g.ben.core.set_chat_mute(&g.ben_chat, until).await,
        SetMute::Ok
    );
    let muted = listed(&g.ben.core).await;
    assert_eq!(
        (muted.notify, muted.mute_until),
        (NotifyLevel::All, Some(until))
    );

    let quiet = post(&g.ana.core, &g.ana_chat, Draft::from("While Ben is muted")).await;
    delivered(&g.ben.core, &g.ben_chat, &quiet).await;
    assert!(
        now_ms() < until,
        "the first message arrived inside the mute"
    );
    tokio::time::sleep(Duration::from_millis(until.saturating_sub(now_ms()) + 50)).await;
    let loud = post(&g.ana.core, &g.ana_chat, Draft::from("After the deadline")).await;
    eventually("Ben is alerted once the deadline passes", || async {
        heard
            .lock()
            .unwrap()
            .iter()
            .any(|body| body.ends_with("After the deadline"))
            .then_some(())
    })
    .await;
    assert!(
        !heard
            .lock()
            .unwrap()
            .iter()
            .any(|body| body.contains("While Ben is muted")),
        "nothing alerted inside the mute"
    );

    let after = listed(&g.ben.core).await;
    assert_eq!(
        (after.notify, after.mute_until, after.unread),
        (NotifyLevel::All, None, 2)
    );
    for id in [quiet, loud] {
        let sent = delivered(&g.ana.core, &g.ana_chat, &id).await;
        assert_eq!(sent.read_at, None, "a mute sends no read receipt");
    }
}

#[tokio::test]
async fn a_mute_reaches_my_other_device_and_zero_ends_it_early() {
    let cell = Cell::start().await;
    let g = Crew::launch(&cell).await;
    let laptop = link_device(&cell, &g.ana, "Laptop").await;
    let laptop_chat = joined(&laptop.core).await.id;
    let now = now_ms();
    for (chat, until, expected) in [
        (g.ana_chat.as_str(), now - 1, SetMute::Invalid),
        (
            g.ana_chat.as_str(),
            now + 400 * 86_400_000,
            SetMute::Invalid,
        ),
        ("no-such-chat", now + 60_000, SetMute::NotFound),
    ] {
        assert_eq!(g.ana.core.set_chat_mute(chat, until).await, expected);
    }

    let until = now + 3_600_000;
    assert_eq!(
        g.ana.core.set_chat_mute(&g.ana_chat, until).await,
        SetMute::Ok
    );
    eventually("the linked device holds the same deadline", || async {
        chat_named(&laptop.core, GROUP).await.filter(|chat| {
            chat.id == laptop_chat
                && chat.mute_until == Some(until)
                && chat.notify == NotifyLevel::All
        })
    })
    .await;
    assert_eq!(listed(&g.ben.core).await.mute_until, None);

    assert_eq!(g.ana.core.set_chat_mute(&g.ana_chat, 0).await, SetMute::Ok);
    assert_eq!(listed(&g.ana.core).await.mute_until, None);
    eventually("the linked device ends the mute early too", || async {
        chat_named(&laptop.core, GROUP)
            .await
            .filter(|chat| chat.id == laptop_chat && chat.mute_until.is_none())
    })
    .await;
}
