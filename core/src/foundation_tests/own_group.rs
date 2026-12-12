//! Private account MLS end to end, with real cells and provisioned sibling
//! credentials (ARCHITECTURE.md D5/D12; envelopes.md E2 and E4).

use super::{Cell, Registered, direct, member_id, peer_token};
use crate::codec::new_id;
use crate::content::{AccountNotice, Body, Envelope, Sync, SyncBlock, SyncContact};
use crate::outcome::{
    Chats, ContactChange, Contacts, DismissNotice, Event, GroupChange, MarkRead, MarkVerified,
    Messages, NoticeKind, Notices, Send, Verification,
};
use crate::store::{StoreError, chats, outbox};
use crate::support::proxy::{BlobFault, Proxy};
use crate::{Core, clock::unix_millis};
#[path = "own_group/targets.rs"]
mod targets;

async fn mail(core: &Core, body: Body) {
    send(core, &Envelope::new(new_id(), unix_millis(), body)).await;
}

async fn send(core: &Core, envelope: &Envelope) {
    core.with_session(|session| session.save(|tx| crate::own::queue(tx, envelope)))
        .await
        .unwrap();
}

pub(super) async fn admit(ana: &Core, sibling: &Core) {
    assert_eq!(ana.add_own_devices().await, GroupChange::Pending);
    ana.flush().await.unwrap();
    sibling.drain().await.unwrap();
    sibling.flush().await.unwrap();
    ana.drain().await.unwrap();
    assert_eq!(ana.add_own_devices().await, GroupChange::Done);
}

async fn hidden(core: &Core, id: &str) {
    assert!(matches!(core.chats().await, Chats::Ok { chats } if chats.is_empty()));
    assert!(matches!(
        core.messages(id, None, None).await,
        Messages::NotFound
    ));
    assert_eq!(core.mark_read(id).await, MarkRead::NotFound);
    assert_eq!(core.send(id, "internal only".into()).await, Send::NotFound);
    assert!(!core.sending(id).await);
}

#[tokio::test]
async fn admission_preserves_waiting_state_and_delivers_one_private_notice() {
    let mut cell = Cell::start().await;
    let proxy = Proxy::start(cell.port).await;
    cell.addr.base = proxy.base.clone();
    let ana = Registered::original(&cell, "Ana", false).await;
    ana.core.ensure_own_group().await.unwrap();
    let id = ana.own_id().await;
    ana.core
        .set_shared_setting("lock_previews", "never")
        .await
        .unwrap();

    let mut laptop = Registered::sibling(&cell, &ana).await;
    laptop
        .core
        .set_shared_setting("receipts", "off")
        .await
        .unwrap();
    laptop
        .core
        .set_shared_setting("lock_previews", "rarely")
        .await
        .unwrap();
    // Logical local stamps advance even inside one wall-clock millisecond.
    ana.core
        .set_shared_setting("lock_previews", "sometimes")
        .await
        .unwrap();
    ana.core
        .set_shared_setting("lock_previews", "never")
        .await
        .unwrap();
    drop(laptop.core);
    let events;
    (laptop.core, events) = laptop.install.open();
    let laptop_reopened = &laptop.core;
    laptop_reopened.ensure_own_group().await.unwrap();
    hidden(laptop_reopened, &id).await;
    // It accepted the Add and delivered the echo. An ambiguous ACK must
    // not park the seed now that the durable Add row has been consumed.
    proxy.fault(
        "POST /v1/mailbox/acks",
        BlobFault::Refuse {
            status: 429,
            code: "rate_limited",
            retry_after: Some(1),
            after_forward: true,
        },
    );
    admit(&ana.core, laptop_reopened).await;
    assert!(proxy.seen.lock().unwrap().iter().any(|entry| {
        entry.request.starts_with("POST /v1/mailbox/acks") && entry.status.contains(" 429 ")
    }));
    assert_eq!(
        ana.core
            .shared_setting("receipts")
            .await
            .unwrap()
            .as_deref(),
        Some("off")
    );
    assert_eq!(
        laptop_reopened
            .shared_setting("lock_previews")
            .await
            .unwrap()
            .as_deref(),
        Some("never")
    );
    assert_eq!(laptop.own_id().await, id);

    // Ordered before the next admission, unseen by Ana: a fast HTTP-success merge seeds stale data.
    laptop_reopened
        .set_shared_setting("lock_previews", "always")
        .await
        .unwrap();
    laptop_reopened.flush().await.unwrap();
    assert_eq!(
        ana.core
            .shared_setting("lock_previews")
            .await
            .unwrap()
            .as_deref(),
        Some("never")
    );

    let tablet = Registered::sibling(&cell, &ana).await;
    tablet
        .core
        .set_shared_setting("receipts", "on")
        .await
        .unwrap();
    let tablet_id = tablet.net().await.device_id().unwrap();
    admit(&ana.core, &tablet.core).await;
    laptop_reopened.drain().await.unwrap();
    assert_eq!(
        tablet
            .core
            .shared_setting("lock_previews")
            .await
            .unwrap()
            .as_deref(),
        Some("always")
    );
    assert_eq!(
        laptop_reopened
            .shared_setting("receipts")
            .await
            .unwrap()
            .as_deref(),
        Some("on")
    );
    for core in [&ana.core, laptop_reopened, &tablet.core] {
        hidden(core, &id).await;
    }

    // A still-admitted writer queued from two epochs back. It must keep
    // the original signed setting after an ordered drain and reseal.
    for _ in 0..2 {
        ana.core
            .with_session(|session| {
                session.save(|tx| {
                    outbox::queue_intent(
                        tx,
                        &id,
                        &crate::sync::commit::CommitIntent::Update,
                        crate::clock::unix_seconds(),
                    )
                })
            })
            .await
            .unwrap();
        ana.core.flush().await.unwrap();
    }
    laptop_reopened
        .set_shared_setting("receipts", "friends")
        .await
        .unwrap();
    laptop_reopened
        .with_session(|session| {
            session.save(|tx| {
                let queued = tx.execute(
                    "UPDATE outbox SET created_at = 1 WHERE chat_id = ?1 AND kind = 'message'",
                    [&id],
                )?;
                assert_eq!(queued, 1, "only the waiting private setting has aged");
                Ok(())
            })
        })
        .await
        .unwrap();
    laptop_reopened.flush().await.unwrap();
    ana.core.drain().await.unwrap();
    assert_eq!(
        ana.core
            .shared_setting("receipts")
            .await
            .unwrap()
            .as_deref(),
        Some("friends")
    );
    assert!(proxy.seen.lock().unwrap().iter().any(|entry| {
        entry
            .request
            .starts_with(&format!("POST /v1/groups/{id}/messages"))
            && entry.status.contains(" 401 ")
            && entry.body.contains("delivery_token")
    }));

    let notice_id = new_id();
    let notice = Envelope::new(
        notice_id.clone(),
        unix_millis(),
        Body::AccountNotice(AccountNotice::device_linked(
            "  Tablet\u{202e}  ".into(),
            "Phone".into(),
            Some(tablet_id),
        )),
    );
    send(&ana.core, &notice).await;
    send(&ana.core, &notice).await;
    ana.core.flush().await.unwrap();
    for core in [&ana.core, laptop_reopened, &tablet.core] {
        core.drain().await.unwrap();
    }
    let Notices::Ok { notices } = laptop_reopened.notices().await else {
        panic!("local notices");
    };
    assert_eq!(notices.len(), 1);
    assert_eq!(
        (&notices[0].id, notices[0].event, notices[0].name.as_str()),
        (&notice_id, NoticeKind::DeviceLinked, "Tablet")
    );
    assert_eq!(
        events
            .lock()
            .unwrap()
            .iter()
            .filter(
                |event| matches!(event, Event::AccountNotice { notice_id: id } if id == &notice_id)
            )
            .count(),
        1
    );
    assert_eq!(
        laptop_reopened.dismiss_notice(&notice_id).await,
        DismissNotice::Done
    );
    send(&ana.core, &notice).await;
    ana.core.flush().await.unwrap();
    laptop_reopened.drain().await.unwrap();
    for core in [&ana.core, laptop_reopened, &tablet.core] {
        assert!(matches!(core.notices().await, Notices::Ok { notices } if notices.is_empty()));
    }
}

#[tokio::test]
async fn an_exhausted_sibling_is_admitted_by_a_last_resort_claim_for_each_group() {
    let cell = Cell::start().await;
    let ana = Registered::original(&cell, "Ana", false).await;
    let ben = Registered::original(&cell, "Ben", false).await;
    let (person_group, _) = direct(&ana, &ben, None, false).await;
    let laptop = Registered::sibling(&cell, &ana).await;
    let device = laptop.net().await.device_id().unwrap();
    laptop.core.refill().await.unwrap();
    // Seed the state left after the ordinary packages were claimed without
    // a Welcome. The cell must issue a fresh fallback ticket for each Add.
    let conn = rusqlite::Connection::open(cell.database()).unwrap();
    assert!(
        conn.execute(
            "UPDATE key_packages SET claimed_at = ?2 WHERE device_id = ?1 AND last_resort = 0",
            rusqlite::params![device, crate::clock::unix_seconds() as i64],
        )
        .unwrap()
            > 0
    );
    drop(conn);
    admit(&ana.core, &laptop.core).await;
    let own_group = ana.own_id().await;
    assert_eq!(laptop.own_reference_status(&own_group).await, 200);
    assert_eq!(laptop.group(&person_group).await.members().count(), 3);
}

#[tokio::test]
async fn own_contact_sync_keeps_real_revocation_and_verification_boundaries() {
    let cell = Cell::start().await;
    let ana = Registered::original(&cell, "Ana", false).await;
    let sibling = Registered::sibling(&cell, &ana).await;
    admit(&ana.core, &sibling.core).await;
    let ben = Registered::original(&cell, "Ben", false).await;
    let (group_id, ana_chat) = direct(&ana, &ben, None, false).await;
    assert_eq!(
        ana.core
            .add_own_device_to_chat(&ana_chat, &sibling.subject)
            .await,
        GroupChange::Pending
    );
    let ana_id = member_id(&ana.identity);
    let ben_id = member_id(&ben.identity);
    let _ = ben.core.register_reach().await;
    ben.core.flush().await.unwrap();
    ana.core.drain().await.unwrap();
    ana.core.flush().await.unwrap();
    sibling.core.drain().await.unwrap();
    let held = peer_token(&sibling.core, &ben_id).await;
    assert!(matches!(
        sibling
            .core
            .create_group("Unconfirmed invite", std::slice::from_ref(&ben_id), false)
            .await,
        crate::outcome::CreateGroup::NotReachable { .. },
    ));
    let _ = sibling.core.register_reach().await;
    assert_eq!(
        ana.core.mark_verified(&ben_id, None).await,
        MarkVerified::Verified
    );
    let Contacts::Ok { contacts } = sibling.core.contacts().await else {
        panic!("contacts");
    };
    assert!(contacts.iter().any(|c| c.id == ben_id
        && c.reachable
        && !c.blocked
        && c.verification == Verification::Unverified
        && c.chat_id.is_some()));

    let _ = ana.core.register_reach().await;
    ana.core.flush().await.unwrap();
    ben.core.drain().await.unwrap();
    let grant = peer_token(&ben.core, &ana_id).await;
    assert_eq!(ben.probe_token(&grant).await, 200);
    assert_eq!(ana.core.block_contact(&ben_id).await, ContactChange::Done);
    let bogus = crate::tokens::ContactToken::generate(&cell.addr.host);
    mail(
        &ana.core,
        Body::Sync(Sync {
            blocks: vec![SyncBlock {
                identity_key: crate::codec::b64url(&ben.identity),
                blocked: false,
                grant_generation: 0,
            }],
            contacts: vec![SyncContact {
                identity_key: crate::codec::b64url(&ben.identity),
                name: None,
                handle_hint: None,
                reach_for_me: Some(bogus.text()),
                reach_generation: 0,
                removed: false,
                grant_generation: 0,
            }],
            ..Sync::default()
        }),
    )
    .await;
    ana.core.flush().await.unwrap();
    sibling.core.drain().await.unwrap();
    assert!(matches!(
        sibling
            .core
            .create_group("Blocked invite", std::slice::from_ref(&ben_id), false)
            .await,
        crate::outcome::CreateGroup::NotReachable { .. },
    ));
    let _ = sibling.core.register_reach().await;
    assert_eq!(peer_token(&sibling.core, &ben_id).await, held);
    assert_eq!(super::cache(&sibling.core, &ben_id).await, (2, true));
    assert_eq!(ben.probe_token(&grant).await, 401);

    // A valid sender in a normal conversation cannot inject own-group content.
    let notice = Envelope::new(
        new_id(),
        unix_millis(),
        Body::AccountNotice(AccountNotice::device_linked(
            "Other account".into(),
            "Peer".into(),
            None,
        )),
    )
    .to_bytes()
    .unwrap();
    ben.core
        .with_session(|session| {
            let chat = chats::by_group(session.store.conn(), &group_id)?.ok_or(StoreError::Db)?;
            session.save(|tx| {
                outbox::queue_message(tx, &chat.id, None, &notice, crate::clock::unix_seconds())
            })
        })
        .await
        .unwrap();
    ben.core.flush().await.unwrap();
    ana.core.drain().await.unwrap();
    assert!(matches!(ana.core.notices().await, Notices::Ok { notices } if notices.is_empty()));
}
