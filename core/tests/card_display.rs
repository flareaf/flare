//! Minimizing a card's detail on one device of one person, through a real
//! cell: nothing is queued or sent, other members and devices are
//! unchanged, the choice survives a restart and leaves with its message,
//! and an ask's tally minimizes only after this person's answer settled
//! (docs/guidelines/app.md F3; docs/guidelines/envelopes.md E2, E3;
//! docs/guidelines/release.md R9 for the web preview half in `web.rs`).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;
#[cfg(feature = "private-link-previews")]
#[path = "card_display/web.rs"]
mod web;

use flare_core::Core;
use flare_core::outcome::{
    Accept, AnswerAsk, CardDetail, CardKind, ChatKind, Contacts, CreateGroup, DeleteForMe, Event,
    Message, MessageState, Messages, SendAsk, SendCard, SetCardCompact,
};
use support::people::{chat_named, connect, create_account, make_account};
use support::{Cell, Device, Running, eventually};

const ROOM: &str = "Allotment";

struct Room {
    ann_install: Device,
    ann: Running,
    ben: Running,
    cy: Running,
    ann_room: String,
    ben_room: String,
    cy_room: String,
}

async fn launch(cell: &Cell) -> Room {
    let ann_install = Device::new(&cell.addr);
    let ann = ann_install.start();
    create_account(&ann.core, "Ann").await;
    let ben = make_account(cell, "Ben").await;
    let cy = make_account(cell, "Cy").await;
    connect(&ann, &ben).await;
    connect(&ann, &cy).await;
    let members = eventually("Ann can add Ben and Cy", || async {
        let Contacts::Ok { contacts } = ann.core.contacts().await else {
            return None;
        };
        let ids: Vec<_> = contacts
            .into_iter()
            .filter(|row| row.reachable && matches!(row.name.as_deref(), Some("Ben" | "Cy")))
            .map(|row| row.id)
            .collect();
        (ids.len() == 2).then_some(ids)
    })
    .await;
    let CreateGroup::Started { chat_id: ann_room } =
        ann.core.create_group(ROOM, &members, false).await
    else {
        panic!("Ann starts the group");
    };
    let ben_room = room_of(&ben.core).await;
    let cy_room = room_of(&cy.core).await;
    Room {
        ann_install,
        ann,
        ben,
        cy,
        ann_room,
        ben_room,
        cy_room,
    }
}

async fn room_of(core: &Core) -> String {
    eventually("three people share the room", || async {
        chat_named(core, ROOM)
            .await
            .filter(|chat| chat.kind == ChatKind::Group && chat.people == 3)
    })
    .await
    .id
}

async fn shown(core: &Core, chat: &str, id: &str) -> Option<Message> {
    let Messages::Ok { messages, .. } = core.messages(chat, None, None).await else {
        return None;
    };
    messages.into_iter().find(|message| message.id == id)
}

async fn arrived(core: &Core, chat: &str, id: &str) -> Message {
    eventually(&format!("message {id} arrives"), || async {
        shown(core, chat, id)
            .await
            .filter(|message| message.state == MessageState::Received)
    })
    .await
}

/// The newest row for `id` this device's views were sent, live.
fn live_row(person: &Running, id: &str) -> Option<Message> {
    let events = person.events.lock().unwrap();
    events.iter().rev().find_map(|event| match event {
        Event::MessagesChanged { messages, .. } => {
            messages.iter().find(|message| message.id == id).cloned()
        }
        _ => None,
    })
}

fn card_detail(message: &Message) -> Option<CardDetail> {
    message.card.as_ref().and_then(|card| card.detail)
}

fn ask_detail(message: &Message) -> Option<CardDetail> {
    message.ask.as_ref().and_then(|ask| ask.detail)
}

const fn detail(compact: bool) -> Option<CardDetail> {
    Some(CardDetail {
        compact,
        revision: 0,
    })
}

async fn set(
    core: &Core,
    chat: &str,
    id: &str,
    kind: CardKind,
    compact: bool,
) -> Result<Message, SetCardCompact> {
    match core.set_card_compact(chat, id, kind, 0, compact).await {
        SetCardCompact::Ok { message } => Ok(message),
        refused => Err(refused),
    }
}

#[tokio::test]
async fn hiding_is_local_and_expires_with_parent() {
    let cell = Cell::start().await;
    let Room {
        ann_install,
        ann,
        ben,
        cy,
        ann_room,
        ben_room,
        cy_room,
    } = launch(&cell).await;
    let SendCard::Queued { message: offer } = ben.core.send_my_card(&ben_room).await else {
        panic!("Ben sends his card");
    };
    let id = offer.id.clone();
    let card = arrived(&ann.core, &ann_room, &id).await;
    assert_eq!(card_detail(&card), detail(false));
    assert_eq!(
        card_detail(&arrived(&cy.core, &cy_room, &id).await),
        detail(false)
    );

    // Ann's mailbox loop stops, so anything her choice queued would wait.
    ann.stop().await;
    let (offline, _) = ann_install.open();
    let minimized = set(&offline, &ann_room, &id, CardKind::Contact, true)
        .await
        .expect("Ann minimizes the card's note");
    assert_eq!(card_detail(&minimized), detail(true));
    let kept = minimized.card.as_ref().expect("the card stays");
    assert_eq!((kept.name.as_str(), kept.can_start), ("Ben", true));
    // The desired state, not a toggle: asking again keeps it.
    let again = set(&offline, &ann_room, &id, CardKind::Contact, true).await;
    assert_eq!(again.map(|message| card_detail(&message)), Ok(detail(true)));
    // Read at another revision, another kind, or a kind this build lacks.
    assert_eq!(
        offline
            .set_card_compact(&ann_room, &id, CardKind::Contact, 1, false)
            .await,
        SetCardCompact::Stale
    );
    assert_eq!(
        set(&offline, &ann_room, &id, CardKind::Ask, true)
            .await
            .err(),
        Some(SetCardCompact::Ineligible)
    );
    let web = if cfg!(feature = "private-link-previews") {
        SetCardCompact::Ineligible
    } else {
        SetCardCompact::Unsupported
    };
    assert_eq!(
        set(&offline, &ann_room, &id, CardKind::Web, true)
            .await
            .err(),
        Some(web)
    );
    assert!(!offline.sending(&ann_room).await, "nothing waits to send");
    drop(offline);

    // A restart keeps it; nobody else's view changed.
    let ann = ann_install.start();
    assert_eq!(
        card_detail(&shown(&ann.core, &ann_room, &id).await.unwrap()),
        detail(true)
    );
    assert_eq!(
        card_detail(&shown(&cy.core, &cy_room, &id).await.unwrap()),
        detail(false)
    );
    assert_eq!(
        card_detail(&shown(&ben.core, &ben_room, &id).await.unwrap()),
        detail(false)
    );
    // Minimizing spent nothing: Cy's Message still starts a chat with Ben.
    assert!(matches!(
        cy.core.accept_card(&cy_room, &id).await,
        Accept::Started { .. }
    ));

    // Shown again, minimized again, then the message leaves Ann's device:
    // its choice goes with it.
    let back = set(&ann.core, &ann_room, &id, CardKind::Contact, false).await;
    assert_eq!(back.map(|message| card_detail(&message)), Ok(detail(false)));
    set(&ann.core, &ann_room, &id, CardKind::Contact, true)
        .await
        .expect("minimized again");
    assert_eq!(
        ann.core
            .delete_for_me(&ann_room, std::slice::from_ref(&id))
            .await,
        DeleteForMe::Deleted { count: 1 }
    );
    assert_eq!(
        set(&ann.core, &ann_room, &id, CardKind::Contact, false)
            .await
            .err(),
        Some(SetCardCompact::NotFound)
    );
}

#[tokio::test]
async fn only_confirmed_answers_can_compact() {
    let cell = Cell::start().await;
    let Room {
        ann,
        ben,
        cy,
        ann_room,
        ben_room,
        cy_room,
        ..
    } = launch(&cell).await;
    let options = vec!["Tuesday".to_owned(), "Saturday".to_owned()];
    let SendAsk::Queued { message: question } = ben
        .core
        .send_ask(&ben_room, "When do we dig?", options)
        .await
    else {
        panic!("Ben asks the room");
    };
    let id = question.id.clone();

    // Ben's own open question, and a question nobody here answered yet.
    assert_eq!(ask_detail(&question), None);
    assert_eq!(
        set(&ben.core, &ben_room, &id, CardKind::Ask, true)
            .await
            .err(),
        Some(SetCardCompact::Ineligible)
    );
    let unanswered = arrived(&cy.core, &cy_room, &id).await;
    assert_eq!(ask_detail(&unanswered), None);
    assert_eq!(
        set(&cy.core, &cy_room, &id, CardKind::Ask, true)
            .await
            .err(),
        Some(SetCardCompact::Ineligible)
    );

    // Cy answers; only once the chat confirmed it may the tally go, and the
    // confirmation itself repaints the row, with no reload.
    assert_eq!(cy.core.answer_ask(&cy_room, &id, 1).await, AnswerAsk::Sent);
    eventually("Cy's confirmed answer repaints the row", || async {
        live_row(&cy, &id).filter(|message| ask_detail(message) == detail(false))
    })
    .await;
    let minimized = set(&cy.core, &cy_room, &id, CardKind::Ask, true)
        .await
        .expect("Cy minimizes the tally");
    let ask = minimized.ask.as_ref().expect("the question stays");
    assert_eq!(
        (ask.question.as_str(), ask.mine, ask.detail),
        ("When do we dig?", Some(1), detail(true))
    );
    assert!(!minimized.ask.as_ref().unwrap().answers.is_empty());

    // Ann sees Cy's answer, still has her own to give, and nothing of Cy's
    // choice; Ben's question stays open to him.
    let ann_view = eventually("Ann sees Cy's answer", || async {
        shown(&ann.core, &ann_room, &id).await.filter(|message| {
            message
                .ask
                .as_ref()
                .is_some_and(|ask| !ask.answers.is_empty())
        })
    })
    .await;
    assert_eq!(ask_detail(&ann_view), None);
    assert_eq!(
        ask_detail(&shown(&ben.core, &ben_room, &id).await.unwrap()),
        None
    );

    // Ann votes too: the live row Cy's device gets keeps her tally minimized.
    assert_eq!(
        ann.core.answer_ask(&ann_room, &id, 0).await,
        AnswerAsk::Sent
    );
    let repainted = eventually("Cy hears Ann's vote", || async {
        live_row(&cy, &id).filter(|message| {
            message
                .ask
                .as_ref()
                .is_some_and(|ask| ask.answers.len() == 2)
        })
    })
    .await;
    assert_eq!(ask_detail(&repainted), detail(true));
    assert_eq!(
        ask_detail(&shown(&cy.core, &cy_room, &id).await.unwrap()),
        detail(true)
    );

    // Brought back, exactly as before.
    let back = set(&cy.core, &cy_room, &id, CardKind::Ask, false).await;
    assert_eq!(back.map(|message| ask_detail(&message)), Ok(detail(false)));
}
