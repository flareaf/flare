//! Direct chats stay readable when the peer's last leaf goes quiet.
//! (ARCHITECTURE.md D5, §8; docs/guidelines/envelopes.md E2, E4).

use std::collections::BTreeSet;
use std::time::Duration;

use flare_core::TestClock;
use flare_core::outcome::{Accept, ChatState, Composer, MessageState, Messages, Retry, Send};

use super::{chat_id, joined_roster, roster, subject};
use crate::support::devices::link_install;
use crate::support::people::{chat_named, connect, create_account, has_message, invite_link, send};
use crate::support::{Cell, Device, eventually};

const DAY: u64 = 24 * 60 * 60;

#[tokio::test]
async fn the_last_peer_leaves_a_read_only_chat_and_a_fresh_invite_can_connect() {
    let cell = Cell::start().await;
    let clock = TestClock::new();
    let phone = Device::new(&cell.addr).with_clock(clock.clone());
    let tablet = Device::new(&cell.addr).with_clock(clock.clone());
    let peer = Device::new(&cell.addr).with_clock(clock.clone());
    let ana = phone.start();
    let ben = peer.start();
    create_account(&ana.core, "Departure Ana").await;
    create_account(&ben.core, "Departure Ben").await;
    let (ana_chat, ben_chat) = connect(&ana, &ben).await;
    link_install(&tablet, &ana, "Departure Tablet").await;
    let sibling = tablet.start();
    let tablet_chat = chat_id(&sibling.core, "Departure Ben").await;
    let tablet_key = subject(&tablet);
    let keys = BTreeSet::from([subject(&phone), tablet_key]);
    let all = BTreeSet::from([subject(&phone), tablet_key, subject(&peer)]);
    let before_direct = joined_roster(&phone, Some(&ana_chat), &all).await;
    let before_own = joined_roster(&phone, None, &keys).await;
    let history = "This message stays in the old chat";
    send(&ben.core, &ben_chat, history).await;
    has_message(&sibling.core, &tablet_chat, history, MessageState::Received).await;
    ben.stop().await;

    // Both local installs remain in the tree when just the remote leaf's
    // observed inactivity reaches the quiet deadline.
    clock.advance(Duration::from_secs(21 * DAY));
    eventually("the sibling rotated in both chats", || async {
        [
            (Some(ana_chat.as_str()), &before_direct),
            (None, &before_own),
        ]
        .iter()
        .all(|(id, before)| {
            roster(&phone, *id).is_some_and(|current| {
                current.refs == before.refs
                    && current.encryption_keys.get(&tablet_key)
                        != before.encryption_keys.get(&tablet_key)
            })
        })
        .then_some(())
    })
    .await;
    sibling.stop().await;
    let (offline, _) = tablet.open();
    let queued_text = "Queued before the peer left";
    let Send::Queued { message } = offline.send(&tablet_chat, queued_text.into()).await else {
        panic!("the offline install still has the peer in its tree");
    };
    drop(offline);

    clock.advance(Duration::from_secs(10 * DAY));
    joined_roster(&phone, Some(&ana_chat), &keys).await;
    let Some(closed) = chat_named(&ana.core, "Departure Ben").await else {
        panic!("the old route stays in the chat list");
    };
    assert_eq!(closed.id, ana_chat);
    assert_eq!(closed.state, ChatState::Stranded);
    assert_eq!(closed.composer, Composer::Removed);
    assert!(matches!(
        ana.core.send(&ana_chat, "No peer left".into()).await,
        Send::Removed
    ));

    let sibling = tablet.start();
    joined_roster(&tablet, Some(&tablet_chat), &keys).await;
    let Messages::Ok { chat, messages, .. } = sibling.core.messages(&tablet_chat, None, None).await
    else {
        panic!("the ordered removal keeps the cached timeline");
    };
    assert_eq!(chat.composer, Composer::Removed);
    assert!(
        messages
            .iter()
            .any(|item| item.text == history && item.state == MessageState::Received)
    );
    assert!(
        messages
            .iter()
            .any(|item| item.id == message.id && item.state == MessageState::Failed)
    );
    assert!(matches!(
        sibling.core.retry(&tablet_chat, &message.id).await,
        Retry::Removed
    ));

    let ben = peer.start();
    let link = invite_link(&ben.core, true).await;
    let Accept::Started { chat_id: new_chat } = ana.core.accept(&link).await else {
        panic!("the stranded chat no longer counts as an existing route");
    };
    assert_ne!(new_chat, ana_chat);
    send(&ana.core, &new_chat, "After reconnecting by invite").await;
    let new_ben_chat = eventually("the peer joins the fresh delivery route", || async {
        chat_named(&ben.core, "Departure Ana")
            .await
            .filter(|chat| chat.id != ben_chat && chat.state == ChatState::Active)
    })
    .await;
    has_message(
        &ben.core,
        &new_ben_chat.id,
        "After reconnecting by invite",
        MessageState::Received,
    )
    .await;
}
