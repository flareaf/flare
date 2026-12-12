//! Restart and hourly admission against a real cell (ARCHITECTURE.md D5, §8).

use super::*;
use crate::support::devices::{approve_link, open_window, wait_for_offer};
use flare_core::outcome::ConfirmLink;

#[tokio::test]
async fn a_restarted_device_adds_a_missed_own_device_within_the_hour() {
    let cell = Cell::start().await;
    let clock = TestClock::new();
    let phone = install(&cell, &clock);
    let laptop = install(&cell, &clock);
    let ben = install(&cell, &clock);
    let phone_running = account(&phone, "Ana").await;
    let ben_running = account(&ben, "Ben").await;
    let (phone_chat, ben_chat) = connect(&phone_running, &ben_running).await;
    let phone_key = subject(&phone);
    let ben_key = subject(&ben);
    let initial = members(&phone, Some(&phone_chat), &[phone_key, ben_key]).await;

    let (laptop_core, _) = laptop.open();
    let (attempt, link) = open_window(&laptop_core, "Laptop").await;
    let comparison = approve_link(&phone_running.core, &link).await;
    wait_for_offer(&laptop_core, &attempt).await;
    phone_running.stop().await;
    let outcome = laptop_core.confirm_link(&attempt, &comparison).await;
    assert!(matches!(outcome, ConfirmLink::Linked { .. }), "{outcome:?}");
    assert_eq!(
        roster(&phone, Some(&phone_chat)).unwrap().refs,
        initial.refs
    );
    assert!(chat_named(&laptop_core, "Ben").await.is_none());
    drop(laptop_core);

    let _reopened_phone = phone.start();
    let laptop_running = laptop.start();
    advance(&clock, HOUR + MINUTE);
    let laptop_chat = admitted_chat(&laptop_running, "Ben").await;
    let laptop_key = subject(&laptop);
    let expected = [phone_key, ben_key, laptop_key];
    let from_laptop = members(&laptop, Some(&laptop_chat), &expected).await;
    let from_ben = members(&ben, Some(&ben_chat), &expected).await;
    assert!(from_ben.epoch > initial.epoch);
    assert_eq!(from_laptop.refs, from_ben.refs);
    send(&ben_running.core, &ben_chat, "After the missed link").await;
    has_message(
        &laptop_running.core,
        &laptop_chat,
        "After the missed link",
        MessageState::Received,
    )
    .await;
}
