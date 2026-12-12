//! MLS/application boundary cases (delivery D2, D15–D17; envelopes E2, E4).

use super::*;
use crate::codec::unb64url;
use crate::groups::apply::refresh;
use crate::mls::{Change, GroupState, Who};
use crate::outcome::GroupSettings;
use crate::sync::commit::{self, BuildIntent};

#[test]
fn an_inactive_route_can_be_readmitted_with_another_mls_id_but_an_active_route_cannot() {
    let (ana, _a) = person("Ana");
    let (mut ben, _b) = person("Ben");
    let mut original = ana.mls.create_group(None, "creator@cell.test").unwrap();
    let first = welcome(&ana, &mut ben, &mut original, 1);
    process(&mut ben, &first).unwrap();
    let old = chat(&ben);

    let mut replacement = ana.mls.create_group(None, "creator@cell.test").unwrap();
    ana.mls
        .commit(&mut replacement, &Change::default())
        .unwrap();
    ana.mls.merge(&mut replacement).unwrap();
    let (package, reference) = ben.mls.key_package(false).unwrap();
    ben.save(|_| Ok(())).unwrap();
    let mut second = welcome_for_package(&ana, &ben, &mut replacement, 2, &package);
    assert!(replacement.epoch() > original.epoch());
    assert!(process(&mut ben, &second).unwrap().is_empty());
    assert_eq!(chat(&ben).mls_group_id, old.mls_group_id);
    assert!(ben.mls.holds_key_package(&reference));
    assert_eq!(cursor(&ben).since, Some(2));

    removal(&ana, &mut ben, &mut original);
    second.seq = 4;
    process(&mut ben, &second).unwrap();
    let new = chat(&ben);
    assert_eq!(new.id, old.id);
    assert_eq!(new.state, ChatState::Active);
    assert_eq!(
        new.mls_group_id.as_slice(),
        replacement.group_id().as_slice()
    );
    assert!(!ben.mls.holds_key_package(&reference));
    assert_eq!(cursor(&ben).since, Some(4));
}

#[test]
fn a_last_resort_key_package_cannot_replace_an_active_group() {
    let (ana, _a) = person("Ana");
    let (mut ben, _b) = person("Ben");
    let mut group = ana.mls.create_group(None, "creator@cell.test").unwrap();
    let first = welcome(&ana, &mut ben, &mut group, 1);
    process(&mut ben, &first).unwrap();
    let previous_epoch = group.epoch();
    let original = chat(&ben);
    // Ana readmits Ben without Ben receiving his Remove.
    ana.mls.remove_for_test(&mut group, &ben.identity);
    let (package, _) = ben.mls.key_package(true).unwrap();
    ben.save(|_| Ok(())).unwrap();
    let second = welcome_for_package(&ana, &ben, &mut group, 2, &package);
    assert!(group.epoch() > previous_epoch);
    assert!(process(&mut ben, &second).unwrap().is_empty());
    assert!(timeline(&ben, &original.id).is_empty());
    assert_eq!(cursor(&ben).since, Some(2));
    assert_eq!(
        ben.mls
            .load_group(&original.mls_group_id)
            .unwrap()
            .unwrap()
            .epoch(),
        previous_epoch
    );
}

#[test]
fn a_person_chat_does_not_admit_another_identity() {
    let (ana, _a) = person("Ana");
    let (mut ben, _b) = person("Ben");
    let (cy, _c) = person("Cy");
    let mut group = ana.mls.create_group(None, "creator@cell.test").unwrap();
    let invite = welcome(&ana, &mut ben, &mut group, 1);
    process(&mut ben, &invite).unwrap();
    let before = group.epoch();
    let (bytes, _) = cy.mls.key_package(false).unwrap();
    let package = ana.mls.claimed_key_package(&bytes, &cy.identity).unwrap();
    let commit = ana
        .mls
        .commit(
            &mut group,
            &Change {
                adds: vec![(package, crate::tokens::key_package_ref(&bytes, "cell.test"))],
                ..Change::default()
            },
        )
        .unwrap();
    process(&mut ben, &item(ItemKind::Commit, 2, commit.commit)).unwrap();
    let kept = ben
        .mls
        .load_group(&chat(&ben).mls_group_id)
        .unwrap()
        .unwrap();
    assert_eq!(kept.epoch(), before);
    assert_eq!(kept.members().count(), 2);
    assert_eq!(cursor(&ben).since, Some(2));
}

#[test]
fn a_conflicting_delivery_binding_passes_without_replacing_the_group() {
    let (ana, _a) = person("Ana");
    let (mut ben, _b) = person("Ben");
    let mut roster = ana.mls.create_group(None, "creator@cell.test").unwrap();
    let first = welcome(&ana, &mut ben, &mut roster, 1);
    process(&mut ben, &first).unwrap();
    let original = chat(&ben);
    let epoch = roster.epoch();
    ana.mls.remove_for_test(&mut roster, &ben.identity);
    // A fresh invitation can use the same MLS group ID, but must not
    // overwrite the local binding to the original delivery namespace.
    let mut second = welcome(&ana, &mut ben, &mut roster, 2);
    let different = "other@cell.test";
    second.group_id = Some(different.into());
    assert!(process(&mut ben, &second).unwrap().is_empty());
    assert!(
        chats::by_group(ben.store.conn(), different)
            .unwrap()
            .is_none()
    );
    assert_eq!(chat(&ben).id, original.id);
    assert_eq!(
        ben.mls
            .load_group(&original.mls_group_id)
            .unwrap()
            .unwrap()
            .epoch(),
        epoch
    );
    assert_eq!(cursor(&ben).since, Some(2));
}

#[test]
fn an_expected_own_welcome_requires_only_devices_of_that_account() {
    let (ana, _a) = person("Ana");
    let (mut ben, _b) = person("Ben");
    let mut roster = ana.mls.create_group(None, "creator@cell.test").unwrap();
    let invite = welcome(&ana, &mut ben, &mut roster, 1);
    let delivery = invite.group_id.as_deref().unwrap();
    ben.save(|tx| {
        tx.execute(
            "INSERT INTO own_group(singleton, group_id) VALUES (1, ?1)",
            [delivery],
        )?;
        Ok(())
    })
    .unwrap();
    assert!(process(&mut ben, &invite).unwrap().is_empty());
    assert!(
        chats::target_by_id(ben.store.conn(), delivery)
            .unwrap()
            .is_none()
    );
    assert!(
        ben.mls
            .load_group(roster.group_id().as_slice())
            .unwrap()
            .is_none()
    );
    assert_eq!(cursor(&ben).since, Some(1));
}

fn stage_permission(ana: &mut Session, who: Who, seq: u64) -> Item {
    let chat = chat(ana);
    let mut group = ana.mls.load_group(&chat.mls_group_id).unwrap().unwrap();
    let intent = CommitIntent::Settings {
        state: GroupSettings {
            send_messages: Some(who),
            ..GroupSettings::default()
        },
    };
    let built = commit::build(ana, &mut group, BuildIntent::Queued(&intent, &chat))
        .unwrap()
        .unwrap();
    let wire: serde_json::Value = serde_json::from_slice(&built.body).unwrap();
    ana.save(|tx| outbox::queue_commit(tx, &chat.id, &built, &intent, 1))
        .unwrap();
    item(
        ItemKind::Commit,
        seq,
        unb64url(wire["commit"].as_str().unwrap()).unwrap(),
    )
}

fn text(ben: &Session, group: &mut MlsGroup, seq: u64, content: &str) -> Item {
    let bytes = Envelope::new(
        seq.to_string(),
        1,
        Content::Text {
            body: content.into(),
            reply_to: None,
            mentions: Vec::new(),
            forwarded: false,
        },
    )
    .to_bytes()
    .unwrap();
    item(
        ItemKind::Message,
        seq,
        ben.mls.encrypt(group, &bytes).unwrap(),
    )
}

#[test]
fn delayed_posts_follow_their_original_policy_after_an_ordered_own_commit() {
    let (mut ana, _a) = person("Ana");
    let (mut ben, _b) = person("Ben");
    let state = GroupState::new("Group", &ana.identity, 2);
    let mut roster = ana
        .mls
        .create_group(Some(&state), "creator@cell.test")
        .unwrap();
    let first = welcome(&ana, &mut ben, &mut roster, 1);
    process(&mut ben, &first).unwrap();
    let me = ana.identity;
    ana.save(|tx| {
        chats::insert(
            tx,
            &NewChat {
                id: "local-group",
                mls_group_id: roster.group_id().as_slice(),
                group_id: Some(GROUP),
                peer_identity: None,
                name_from_invite: None,
                kind: ChatKind::Group,
            },
            1,
        )?;
        let local = chats::by_id(tx, "local-group")?.unwrap();
        refresh(tx, &me, &local, &roster, None, &[], None)?;
        Ok(())
    })
    .unwrap();

    let mut guest = ben
        .mls
        .load_group(&chat(&ben).mls_group_id)
        .unwrap()
        .unwrap();
    let allowed = text(&ben, &mut guest, 1, "allowed when sent");
    ben.save(|_| Ok(())).unwrap();
    let restricted = stage_permission(&mut ana, Who::Admins, 2);
    // A matching MLS byte string on the wrong mailbox kind must not settle.
    let mut mislabeled = restricted.clone();
    mislabeled.kind = ItemKind::Message;
    mislabeled.seq = 1;
    process(&mut ana, &mislabeled).unwrap();
    assert!(outbox::commit_waiting(ana.store.conn(), "local-group").unwrap());
    process(&mut ana, &restricted).unwrap();
    assert!(!outbox::commit_waiting(ana.store.conn(), "local-group").unwrap());
    // Normally the prior post's seq is earlier than the commit echo. The
    // local HTTP success can merge first, so use the same MLS state here
    // to exercise application of a late prior-epoch post.
    let mut allowed = allowed;
    allowed.seq = 3;
    process(&mut ana, &allowed).unwrap();

    process(&mut ben, &restricted).unwrap();
    let mut guest = ben
        .mls
        .load_group(&chat(&ben).mls_group_id)
        .unwrap()
        .unwrap();
    let denied = text(&ben, &mut guest, 4, "denied when sent");
    let reopened = stage_permission(&mut ana, Who::Everyone, 4);
    process(&mut ana, &reopened).unwrap();
    let mut denied = denied;
    denied.seq = 5;
    process(&mut ana, &denied).unwrap();
    let stored = timeline(&ana, "local-group");
    assert!(
        stored
            .iter()
            .any(|row| row.message.text == "allowed when sent")
    );
    assert!(
        !stored
            .iter()
            .any(|row| row.message.text == "denied when sent")
    );
    assert_eq!(cursor(&ana).since, Some(5));
}
