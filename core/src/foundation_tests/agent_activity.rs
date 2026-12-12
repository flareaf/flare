//! Real-cell asks, held sends and sponsor verdicts (ARCHITECTURE.md §6;
//! docs/guidelines/envelopes.md E4; roadmap task 26).

#[path = "agent_activity/notifications.rs"]
mod notifications;
#[path = "agent_activity/review.rs"]
mod review;
#[path = "agent_activity/sponsor.rs"]
mod sponsor;

use openmls::prelude::MlsGroup;
use serde_json::json;

use super::agent_conversation::named;
use super::agent_host::ClaimedHost;
use super::fixture::verified_peer;
use super::{Cell, Registered, own_group};
use crate::Core;
use crate::clock::unix_millis;
use crate::content::{Body, Envelope};
use crate::mls::Processed;
use crate::net::mailbox;
use crate::outcome::{
    AnswerAsk, AskView, Audience, Event, Messages, NeedsYou, NeedsYouItem, SendAsk,
};
use crate::store::chats;

#[tokio::test]
async fn a_person_asks_and_a_siblings_answer_is_one_shared_choice() {
    let cell = Cell::start().await;
    let ana = Registered::original(&cell, "Ana", false).await;
    let ben = Registered::original(&cell, "Ben", false).await;
    let ben_laptop = Registered::sibling(&cell, &ben).await;
    // A linked device keeps the account's display name, not the fixture's
    // distinct device label. The group must attribute both votes to Ben.
    ben_laptop
        .core
        .with_session(|session| {
            session.save(|tx| {
                tx.execute("UPDATE account SET name = 'Ben' WHERE id = 1", [])?;
                Ok(())
            })
        })
        .await
        .unwrap();
    own_group::admit(&ben.core, &ben_laptop.core).await;
    let contact = verified_peer(&ana, &ben).await;
    let chat = named(&ana.core, &contact, "Lunch crew").await;
    let cell_chat = delivery(&ana.core, &chat).await;
    ben.core.drain().await.unwrap();
    ben_laptop.core.drain().await.unwrap();
    let bchat = ben.chat(&cell_chat).await;
    let lchat = ben_laptop.chat(&cell_chat).await;
    drop(ben_laptop.core);
    let (laptop, events) = ben_laptop.install.open();

    for (question, options) in [
        ("", choices()),
        ("Lunch?", vec!["One".into()]),
        ("Lunch?", vec!["One".into(); 5]),
    ] {
        assert_eq!(
            ana.core.send_ask(&chat, question, options).await,
            SendAsk::Invalid
        );
    }
    let SendAsk::Queued { message } = ana.core.send_ask(&chat, " Lunch? ", choices()).await else {
        panic!("a valid human ask is queued");
    };
    let ask = message.id;
    ana.core.flush().await.unwrap();
    ben.core.drain().await.unwrap();
    laptop.drain().await.unwrap();
    assert!(items(&laptop).await.iter().any(|item| matches!(item,
        NeedsYouItem::Ask {ask_id, from_agent:false, question, ..} if ask_id == &ask && question == "Lunch?")));
    assert!(
        events
            .lock()
            .unwrap()
            .iter()
            .any(|event| matches!(event, Event::NeedsYouChanged))
    );
    assert_eq!(
        view(&ben.core, &bchat, &ask).await.audience,
        Audience::Group
    );
    assert_eq!(ben.core.answer_ask(&bchat, &ask, 2).await, AnswerAsk::Gone);
    notifications::answer_once(&ben.core, &bchat, &ask, &choices()).await;
    ben.core.flush().await.unwrap();
    ana.core.drain().await.unwrap();
    laptop.drain().await.unwrap();
    assert!(items(&laptop).await.is_empty());
    assert_eq!(view(&laptop, &lchat, &ask).await.mine, Some(0));

    assert_eq!(laptop.answer_ask(&lchat, &ask, 1).await, AnswerAsk::Sent);
    laptop.flush().await.unwrap();
    ana.core.drain().await.unwrap();
    ben.core.drain().await.unwrap();
    let voted = view(&ana.core, &chat, &ask).await.answers;
    assert_eq!(voted.len(), 1);
    assert_eq!(
        (voted[0].name.as_deref(), voted[0].option),
        (Some("Ben"), 1)
    );
    assert_eq!(view(&ben.core, &bchat, &ask).await.mine, Some(1));
}

fn choices() -> Vec<String> {
    vec!["Yes".into(), "No".into()]
}

async fn view(core: &Core, chat: &str, ask: &str) -> AskView {
    let Messages::Ok { messages, .. } = core.messages(chat, None, None).await else {
        panic!("timeline");
    };
    *messages
        .into_iter()
        .find(|m| m.id == ask)
        .unwrap()
        .ask
        .unwrap()
}

async fn delivery(core: &Core, chat: &str) -> String {
    core.with_session(|s| {
        Ok(chats::by_id(s.store.conn(), chat)?
            .unwrap()
            .group_id
            .unwrap())
    })
    .await
    .unwrap()
}

fn sibling_chat(
    session: &crate::session::Session,
    delivery: &str,
) -> Result<String, crate::store::StoreError> {
    Ok(chats::by_group(session.store.conn(), delivery)?.unwrap().id)
}

async fn items(core: &Core) -> Vec<NeedsYouItem> {
    let NeedsYou::List { items } = core.needs_you().await else {
        panic!("needs-you projection");
    };
    items
}

fn held(send_id: &str, target: &str) -> Body {
    Body::HeldSend {
        send_id: send_id.into(),
        conversation: target.into(),
        content: json!({"kind":"text", "body":"Ready 🌱 HTTPS://example.org"}),
    }
}

async fn post(host: &ClaimedHost, delivery: &str, group: &mut MlsGroup, body: Body) -> String {
    let packet = Envelope::new(crate::codec::new_id(), unix_millis(), body);
    let bytes = host
        .mls
        .encrypt(group, &packet.to_bytes().unwrap())
        .unwrap();
    assert_eq!(host.token_send_status(delivery, bytes).await, 202);
    packet.id
}

async fn heard(
    host: &ClaimedHost,
    delivery: &str,
    group: &mut MlsGroup,
    after: &mut u64,
) -> Vec<Body> {
    let mut bodies = Vec::new();
    for item in host
        .mailbox()
        .await
        .into_iter()
        .filter(|item| item.group_id.as_deref() == Some(delivery))
    {
        if item.seq <= *after {
            continue;
        }
        *after = item.seq;
        if item.kind == mailbox::Kind::Message
            && let Ok(Processed::Application { bytes, .. }) = host.mls.process(group, &item.bytes)
        {
            bodies.push(Envelope::from_bytes(&bytes).unwrap().body);
        }
    }
    bodies
}
