//! Real-cell proof for the linked-device prerequisites: preserve a legacy
//! direct conversation through a leaf change, and converge on one live
//! reach grant across account devices (ARCHITECTURE.md D5, §§4–5; keys.md K3).

#![allow(clippy::unwrap_used, clippy::panic)]

#[path = "foundation_tests/agent_activity.rs"]
mod agent_activity;
#[path = "foundation_tests/agent_conversation.rs"]
mod agent_conversation;
#[path = "foundation_tests/agent_host.rs"]
mod agent_host;
#[path = "foundation_tests/agent_host_files.rs"]
mod agent_host_files;
#[path = "foundation_tests/agent_host_runtime.rs"]
mod agent_host_runtime;
#[path = "foundation_tests/agent_pairing.rs"]
mod agent_pairing;
#[path = "foundation_tests/agent_revocation.rs"]
mod agent_revocation;

#[path = "foundation_tests/connection_requests.rs"]
mod connection_requests;
#[path = "foundation_tests/copies.rs"]
mod copies;
#[path = "foundation_tests/engagement_host.rs"]
mod engagement_host;
#[path = "foundation_tests/engagement_join.rs"]
mod engagement_join;
#[path = "foundation_tests/engagement_lifecycle.rs"]
mod engagement_lifecycle;
#[path = "foundation_tests/engagement_list.rs"]
mod engagement_list;
#[path = "foundation_tests/engagement_sponsor.rs"]
mod engagement_sponsor;
#[path = "foundation_tests/fixture.rs"]
mod fixture;
#[path = "foundation_tests/key_changes.rs"]
mod key_changes;
#[path = "foundation_tests/key_refill.rs"]
mod key_refill;
#[path = "foundation_tests/own_group.rs"]
mod own_group;
#[path = "foundation_tests/reach.rs"]
mod reach;
#[path = "foundation_tests/seen.rs"]
mod seen;

use rusqlite::Connection;

use crate::mls;
use crate::outcome::{
    Chats, Composer, ContactChange, Contacts, GroupChange, MarkVerified, Send, Verification,
};
use crate::store::{StoreError, contacts};
use crate::support::{Cell, eventually};
use crate::tokens::ContactToken;
use crate::{Core, member_id};
use fixture::{Registered, direct};

struct Run(tokio::task::JoinHandle<()>);

impl Run {
    fn start(core: &Core) -> Self {
        let core = core.clone();
        Self(tokio::spawn(async move { core.run().await }))
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[tokio::test]
async fn legacy_direct_keeps_history_while_adding_and_removing_only_one_leaf() {
    let cell = Cell::start().await;
    let ana = Registered::original(&cell, "Ana", true).await;
    let ben = Registered::original(&cell, "Ben", true).await;
    let (group_id, ana_chat) = direct(&ana, &ben, None, true).await;
    let ben_chat = ben.chat(&group_id).await;
    assert!(
        mls::admitted_refs(&ana.group(&group_id).await)
            .unwrap()
            .0
            .is_empty()
    );
    ben.send(&ben_chat, "pre-F1 history").await;
    ana.core.drain().await.unwrap();
    let before = ana
        .message_identity(&ana_chat, "pre-F1 history")
        .await
        .unwrap();

    // Apply mailbox pressure to the first upgrade offer without dropping
    // its adjacent capability commit. Agreement must be reacquired.
    ben.core.drain().await.unwrap();
    ana.core.upgrade_legacy_chats().await.unwrap();
    ana.core.flush().await.unwrap();
    drop_offer(&cell, &ben, &group_id);

    let _ana = Run::start(&ana.core);
    let _ben = Run::start(&ben.core);
    eventually("both upgraded contexts retain the original 1:1", || async {
        let a = ana.group(&group_id).await;
        let b = ben.group(&group_id).await;
        let a_refs = mls::admitted_refs(&a).unwrap();
        let b_refs = mls::admitted_refs(&b).unwrap();
        (a_refs.0.len() == 2 && a_refs == b_refs).then_some(())
    })
    .await;
    assert_eq!(ana.chat(&group_id).await, ana_chat);
    assert_eq!(
        ana.message_identity(&ana_chat, "pre-F1 history").await,
        Some(before.clone())
    );

    let laptop = Registered::sibling(&cell, &ana).await;
    let _laptop = Run::start(&laptop.core);
    eventually("legacy upgrade has settled before admission", || async {
        let still_queued = ana
            .core
            .with_session(|s| {
                Ok(crate::store::outbox::commit_waiting(
                    s.store.conn(),
                    &ana_chat,
                )?)
            })
            .await
            .unwrap();
        (!still_queued && ana.core.reach_ready_for_link().await).then_some(())
    })
    .await;
    assert_eq!(
        ana.core
            .add_own_device_to_chat(&ana_chat, &ben.subject)
            .await,
        GroupChange::NotAllowed
    );
    assert_eq!(
        ana.core
            .add_own_device_to_chat(&ana_chat, &laptop.subject)
            .await,
        GroupChange::Pending
    );
    let laptop_chat = eventually("the laptop's Welcome reaches its mailbox", || async {
        let crate::outcome::Chats::Ok { chats } = laptop.core.chats().await else {
            return None;
        };
        chats
            .into_iter()
            .find(|chat| chat.kind == crate::outcome::ChatKind::Person)
            .map(|chat| chat.id)
    })
    .await;
    assert_eq!(laptop.chat(&group_id).await, laptop_chat);
    assert_eq!(
        ana.core
            .add_own_device_to_chat(&ana_chat, &laptop.subject)
            .await,
        GroupChange::Done
    );
    eventually("three exact leaves on the original peer", || async {
        (ben.group(&group_id).await.members().count() == 3).then_some(())
    })
    .await;
    assert_eq!(laptop.own_reference_status(&group_id).await, 200);
    ben.send(&ben_chat, "new work on every device").await;
    eventually("the joined laptop reads new messages", || async {
        laptop
            .message_identity(&laptop_chat, "new work on every device")
            .await
    })
    .await;
    assert_eq!(
        ana.core
            .remove_own_device_from_chat(&ana_chat, &ben.subject)
            .await,
        GroupChange::NotAllowed
    );
    assert_eq!(
        ana.core
            .remove_own_device_from_chat(&ana_chat, &laptop.subject)
            .await,
        GroupChange::Pending
    );
    eventually("only the laptop's member reference is gone", || async {
        let group = ben.group(&group_id).await;
        let subjects: Vec<_> = mls::members(&group)
            .map(|leaf| leaf.unwrap().1.subject_key)
            .collect();
        (subjects.len() == 2 && subjects.contains(&ana.subject) && subjects.contains(&ben.subject))
            .then_some(())
    })
    .await;
    assert_eq!(laptop.own_reference_status(&group_id).await, 404);
    eventually(
        "the ordered removal closes the laptop's composer",
        || async {
            let Chats::Ok { chats } = laptop.core.chats().await else {
                return None;
            };
            chats
                .iter()
                .any(|chat| chat.id == laptop_chat && chat.composer == Composer::Removed)
                .then_some(())
        },
    )
    .await;
    assert_eq!(
        laptop.core.send(&laptop_chat, "not sent".into()).await,
        Send::Removed
    );
    assert_eq!(
        ana.message_identity(&ana_chat, "pre-F1 history").await,
        Some(before)
    );
    ana.send(&ana_chat, "still linked to Ben").await;
    eventually("the remaining devices continue the same chat", || async {
        ben.message_identity(&ben_chat, "still linked to Ben").await
    })
    .await;
}

#[tokio::test]
async fn same_account_devices_cannot_mint_competing_or_resurrected_grants() {
    let cell = Cell::start().await;
    let ana = Registered::original(&cell, "Ana", false).await;
    let ben = Registered::original(&cell, "Ben", false).await;
    let laptop = Registered::sibling(&cell, &ana).await;
    let (group_id, _) = direct(&ana, &ben, Some(&laptop), false).await;
    assert_eq!(ana.own_id().await, laptop.own_id().await);
    let ben_id = member_id(&ben.identity);
    let ana_id = member_id(&ana.identity);
    assert_eq!(grant_count(&cell, &ana.identity), 0);

    // Both see the same 1:1 before either has a local reach record. No own
    // group sync has occurred; the real cell must resolve the mint race.
    let _ = tokio::join!(ana.core.register_reach(), laptop.core.register_reach());
    assert_eq!(grant_count(&cell, &ana.identity), 1);
    assert_eq!(cache(&ana.core, &ben_id).await, (1, false));
    assert_eq!(cache(&laptop.core, &ben_id).await, (1, false));
    assert_eq!(
        ana.core.mark_verified(&ben_id, None).await,
        MarkVerified::Verified
    );
    let Contacts::Ok { contacts } = laptop.core.contacts().await else {
        panic!("contact snapshot")
    };
    assert_eq!(
        contacts
            .iter()
            .find(|c| c.id == ben_id)
            .unwrap()
            .verification,
        Verification::Unverified
    );
    ana.core.flush().await.unwrap();
    laptop.core.flush().await.unwrap();
    ben.core.drain().await.unwrap();
    let first = peer_token(&ben.core, &ana_id).await;
    assert_eq!(ben.probe_token(&first).await, 200);

    assert_eq!(
        laptop.core.block_contact(&ben_id).await,
        ContactChange::Done
    );
    assert_eq!(grant_count(&cell, &ana.identity), 0);
    assert_eq!(ben.probe_token(&first).await, 401);
    assert_eq!(cache(&ana.core, &ben_id).await, (1, false));
    drop(ana.core);
    let (restarted, _) = ana.install.open();
    let _ = restarted.register_reach().await;
    assert_eq!(cache(&restarted, &ben_id).await, (2, true));
    assert_eq!(grant_count(&cell, &ana.identity), 0);

    assert_eq!(
        restarted.unblock_contact(&ben_id).await,
        ContactChange::Done
    );
    let _ = tokio::join!(restarted.register_reach(), laptop.core.register_reach());
    assert_eq!(grant_count(&cell, &ana.identity), 1);
    restarted.flush().await.unwrap();
    laptop.core.flush().await.unwrap();
    ben.core.drain().await.unwrap();
    let second = peer_token(&ben.core, &ana_id).await;
    assert_ne!(first.selector, second.selector);
    assert_eq!(ben.probe_token(&first).await, 401);
    assert_eq!(ben.probe_token(&second).await, 200);
    assert_eq!(ben.group(&group_id).await.members().count(), 3);
}

async fn cache(core: &Core, id: &str) -> (u64, bool) {
    core.with_session(|session| {
        let row = contacts::reach_by_id(session.store.conn(), id)?.unwrap();
        Ok((row.generation, row.blocked))
    })
    .await
    .unwrap()
}

async fn peer_token(core: &Core, id: &str) -> ContactToken {
    core.with_session(|session| {
        let text = contacts::row_by_id(session.store.conn(), id)?
            .unwrap()
            .reach
            .unwrap();
        ContactToken::parse(&text).ok_or(StoreError::Db.into())
    })
    .await
    .unwrap()
}

fn grant_count(cell: &Cell, identity: &[u8; 32]) -> i64 {
    Connection::open_with_flags(cell.database(), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM contact_tokens WHERE identity_key = ?1",
            [identity.as_slice()],
            |row| row.get(0),
        )
        .unwrap()
}

fn drop_offer(cell: &Cell, recipient: &Registered, group_id: &str) {
    let mut conn = Connection::open(cell.database()).unwrap();
    let tx = conn.transaction().unwrap();
    let mailbox: i64 = tx.query_row(
        "SELECT m.mailbox_id FROM mailboxes m JOIN devices d USING(device_id) WHERE d.subject_key = ?1",
        [recipient.subject.as_slice()],
        |row| row.get(0),
    ).unwrap();
    let commits: i64 = tx.query_row(
        "SELECT count(*) FROM mailbox_items WHERE mailbox_id = ?1 AND group_id = ?2 AND kind = 'commit'",
        rusqlite::params![mailbox, group_id],
        |row| row.get(0),
    ).unwrap();
    assert!(commits > 0, "a capability commit is retained");
    let bytes: i64 = tx
        .query_row(
            "DELETE FROM mailbox_items WHERE mailbox_id = ?1 AND seq = (
             SELECT min(seq) FROM mailbox_items
             WHERE mailbox_id = ?1 AND group_id = ?2 AND kind = 'message'
         ) RETURNING length(ciphertext)",
            rusqlite::params![mailbox, group_id],
            |row| row.get(0),
        )
        .unwrap();
    tx.execute(
        "UPDATE mailboxes SET held_items = held_items - 1, held_bytes = held_bytes - ?2 WHERE mailbox_id = ?1",
        rusqlite::params![mailbox, bytes],
    ).unwrap();
    tx.commit().unwrap();
}
