//! Competing maintenance commits and late local activations against a real
//! cell (ARCHITECTURE.md D5, §8; envelopes.md E4 and delivery.md D15–D17).

#![allow(clippy::unwrap_used)]

use super::*;
use crate::outcome::{Event, MessageState, RelinkDevice};
use crate::store::own;
use crate::support::{
    Cell, Device, Running,
    devices::{link_device, link_install},
    eventually,
    people::{connect, create_account, has_message, make_account, send},
    proxy::{BlobFault, Proxy},
};
use std::time::Duration;

async fn private_epoch(core: &Core) -> u64 {
    core.with_session(|s| {
        let id = own::delivery_id(s.store.conn())?.ok_or(Failure::State)?;
        let mls = own::approved(s.store.conn(), &id)?
            .flatten()
            .ok_or(Failure::State)?;
        let group = s.mls.load_group(&mls)?.ok_or(Failure::Mls)?;
        Ok(group.epoch().as_u64())
    })
    .await
    .unwrap()
}

async fn device_subject(core: &Core) -> [u8; 32] {
    core.with_session(|s| Ok(s.net.subject_key()))
        .await
        .unwrap()
}

async fn seen_link(approver: &Running) {
    eventually(
        "the exact joining leaf is admitted and announces itself",
        || async {
            approver
                .events
                .lock()
                .unwrap()
                .contains(&Event::DevicesChanged)
                .then_some(())
        },
    )
    .await;
    approver.events.lock().unwrap().clear();
}

async fn planned(core: &Core, group: &str, leaf: &[u8; 32]) -> bool {
    core.with_session(|s| Ok(maintaining(s.store.conn(), group, &b64url(leaf))?))
        .await
        .unwrap()
}

#[tokio::test]
async fn an_already_revoked_leaf_is_swept_when_an_old_chat_becomes_active() {
    let cell = Cell::start().await;
    let installation = Device::new(&cell.addr);
    let ana = installation.start();
    create_account(&ana.core, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    let (chat, _) = connect(&ana, &ben).await;
    let laptop = link_device(&cell, &ana, "Laptop").await;
    seen_link(&ana).await;
    let target = device_subject(&laptop.core).await;
    let core = ana.core.clone();
    drop((laptop, ben, ana));

    core.with_session(|s| {
        let (_, group) = active_group(s, &chat)?.ok_or(Failure::State)?;
        assert!(
            group
                .members()
                .any(|leaf| leaf.signature_key.as_slice() == target)
        );
        s.save(|tx| {
            leaves::quiet_put(tx, &target, "removed", unix_seconds())?;
            chats::set_state(tx, &chat, ChatState::Removed)
        })
    })
    .await
    .unwrap();
    core.maintain_devices(unix_seconds()).await.unwrap();
    assert!(!planned(&core, &chat, &target).await);
    core.with_session(|s| s.save(|tx| chats::set_state(tx, &chat, ChatState::Active)))
        .await
        .unwrap();
    core.maintain_devices(unix_seconds()).await.unwrap();
    assert!(planned(&core, &chat, &target).await);
    core.flush().await.unwrap();
    core.with_session(|s| {
        let (_, group) = active_group(s, &chat)?.ok_or(Failure::State)?;
        let actual: HashSet<_> = mls::members(&group)
            .map(|m| m.unwrap().1.subject_key)
            .collect();
        assert!(!actual.contains(&target));
        assert!(actual.contains(&s.net.subject_key()));
        assert_eq!(actual.len(), 2);
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn racing_removers_do_not_leave_a_failed_exact_leaf_intent() {
    let cell = Cell::start().await;
    let clock = crate::TestClock::new();
    let primary = Device::new(&cell.addr).with_clock(clock.clone());
    let sibling = Device::new(&cell.addr).with_clock(clock.clone());
    let absent = Device::new(&cell.addr).with_clock(clock.clone());
    let primary = primary.start();
    create_account(&primary.core, "Ana").await;
    link_install(&sibling, &primary, "Tablet").await;
    let sibling = sibling.start();
    seen_link(&primary).await;
    link_install(&absent, &primary, "Laptop").await;
    let absent = absent.start();
    seen_link(&primary).await;
    let target = device_subject(&absent.core).await;
    drop(absent);
    let base = private_epoch(&primary.core).await;
    clock.advance(Duration::from_secs(21 * 86_400));
    eventually(
        "both surviving devices made accepted key updates",
        || async {
            (private_epoch(&primary.core).await >= base + 2
                && private_epoch(&sibling.core).await >= base + 2)
                .then_some(())
        },
    )
    .await;
    let house = primary
        .core
        .with_session(|s| Ok(own::delivery_id(s.store.conn())?.unwrap()))
        .await
        .unwrap();
    let first = primary.core.clone();
    let second = sibling.core.clone();
    drop((primary, sibling));
    clock.advance(Duration::from_secs(10 * 86_400));
    let now = first.inner.maintenance.now();
    first.maintain_devices(now).await.unwrap();
    second.maintain_devices(now).await.unwrap();
    assert!(planned(&first, &house, &target).await);
    assert!(planned(&second, &house, &target).await);
    first.flush().await.unwrap();
    second.flush().await.unwrap();
    let allowed = HashSet::from([device_subject(&first).await, device_subject(&second).await]);
    for core in [&first, &second] {
        core.drain().await.unwrap();
        core.with_session(|s| {
            let (_, group) = active_group(s, &house)?.ok_or(Failure::State)?;
            let actual: HashSet<_> = mls::members(&group).map(|m| m.unwrap().1.subject_key).collect();
            assert_eq!(actual, allowed);
            let failure: bool = s.store.conn().query_row(
                "SELECT EXISTS(SELECT 1 FROM outbox WHERE kind = 'commit' AND chat_id = ?1 AND failed)",
                [&house], |row| row.get(0),
            ).map_err(StoreError::from)?;
            assert!(!failure);
            Ok(())
        }).await.unwrap();
        assert!(!planned(core, &house, &target).await);
    }
}

async fn reference(core: &Core, chat: &str, leaf: &[u8; 32]) -> Option<String> {
    core.with_session(|session| {
        let (_, group) = active_group(session, chat)?.ok_or(Failure::State)?;
        Ok(mls::admitted_refs(&group)?.0.remove(&b64url(leaf)))
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn a_refused_removal_rechecks_after_the_sibling_links_back() {
    const DAY: u64 = 86_400;
    let cell = Cell::start().await;
    let clock = crate::TestClock::new();
    let mut primary = Device::new(&cell.addr).with_clock(clock.clone());
    let laptop = Device::new(&cell.addr).with_clock(clock.clone());
    let peer = Device::new(&cell.addr).with_clock(clock.clone());
    let ana = primary.start();
    let ben = peer.start();
    create_account(&ana.core, "Ana").await;
    create_account(&ben.core, "Ben").await;
    let (chat, _) = connect(&ana, &ben).await;
    link_install(&laptop, &ana, "Laptop").await;
    let linked = laptop.start();
    seen_link(&ana).await;
    let target = device_subject(&linked.core).await;
    let target_id = linked
        .core
        .with_session(|s| Ok(s.net.device_id().ok_or(Failure::State)?.to_owned()))
        .await
        .unwrap();
    let before = eventually(
        "the original delivery reference is on the regular chat",
        || async { reference(&ana.core, &chat, &target).await },
    )
    .await;
    linked.stop().await;

    clock.advance(Duration::from_secs(21 * DAY));
    let peer_leaf = device_subject(&ben.core).await;
    eventually(
        "the peer's accepted update keeps its leaf from going quiet",
        || async {
            ana.core
                .with_session(|s| {
                    let at = leaves::seen_or_now(s.store.conn(), &chat, &peer_leaf, 0)?;
                    Ok((at >= 21 * DAY).then_some(()))
                })
                .await
                .unwrap()
        },
    )
    .await;
    // Reopen only after the old app and every task holding its Core are gone:
    // until then its store and profile lock are busy, and the new app's
    // first session attempt fails with State.
    ana.stop().await;
    drop(ben);
    let proxy = Proxy::start(cell.port).await;
    primary.addr.base.clone_from(&proxy.base);
    let (ana, _) = primary.open();
    // Finish the earlier weekly turn before advancing to the quiet deadline.
    ana.drain().await.unwrap();
    ana.flush().await.unwrap();
    clock.advance(Duration::from_secs(10 * DAY));
    let now = ana.inner.maintenance.now();
    // Settle the own Remove and the unrelated weekly key update before
    // targeting the regular chat's removal request.
    ana.maintain_devices(now).await.unwrap();
    ana.flush().await.unwrap();
    assert!(
        ana.with_session(|s| Ok(leaves::admission_blocked(s.store.conn(), &target)?))
            .await
            .unwrap()
    );

    let delivery_id = ana
        .with_session(|s| {
            Ok(chats::target_by_id(s.store.conn(), &chat)?
                .and_then(|chat| chat.group_id)
                .unwrap())
        })
        .await
        .unwrap();
    proxy.fault(
        &format!("POST /v1/groups/{delivery_id}/commits "),
        BlobFault::Refuse {
            status: 429,
            code: "rate_limited",
            retry_after: Some(60),
            after_forward: false,
        },
    );
    ana.maintain_devices(now).await.unwrap();
    ana.flush().await.unwrap();
    let waiting = ana
        .with_session(|s| {
            Ok(s.store
                .conn()
                .query_row(
                    "SELECT seq FROM outbox WHERE chat_id = ?1 AND not_before > 0 AND NOT failed
             AND json_extract(intent, '$.kind') = 'maintain_leaves'",
                    [&chat],
                    |row| row.get::<_, i64>(0),
                )
                .map_err(StoreError::from)?)
        })
        .await
        .unwrap();

    assert_eq!(ana.relink_device(&target_id).await, RelinkDevice::Pending);
    ana.flush().await.unwrap();
    assert_eq!(ana.relink_device(&target_id).await, RelinkDevice::Linked);
    ana.with_session(|s| s.save(|tx| outbox::clear_wait(tx, waiting, i64::MAX as u64)))
        .await
        .unwrap();
    ana.flush().await.unwrap();
    assert!(!planned(&ana, &chat, &target).await);
    assert_eq!(
        reference(&ana, &chat, &target).await.as_deref(),
        Some(before.as_str())
    );
    let laptop = laptop.start();
    send(&ana, &chat, "Still on this chat").await;
    ana.flush().await.unwrap();
    let sibling_chat = eventually("the laptop still has the direct chat", || async {
        crate::support::people::chat_named(&laptop.core, "Ben")
            .await
            .map(|chat| chat.id)
    })
    .await;
    has_message(
        &laptop.core,
        &sibling_chat,
        "Still on this chat",
        MessageState::Sent,
    )
    .await;
}
