//! Ordered direct departure and readmission, and chats the rejoin removal
//! stranded (ARCHITECTURE.md §4, §8; docs/guidelines/delivery.md D2, D15;
//! docs/guidelines/envelopes.md E2, E4).

use super::*;
use crate::mls::{Change, GroupState};
use crate::store::leaves;

#[test]
fn a_peer_commit_closes_the_route_until_the_same_account_is_ordered_back() {
    let identity = SigningKey::from_bytes(&random());
    let (ana, _a) = person_for("Ana", &identity);
    let (mut tablet, _t) = person_for("Tablet", &identity);
    let (mut revoked, _r) = person_for("Revoked", &identity);
    let (mut ben, _b) = person("Ben");
    let mut group = ana.mls.create_group(None, "creator@cell.test").unwrap();
    let _ = welcome(&ana, &mut ben, &mut group, 1);
    let _ = welcome(&ana, &mut revoked, &mut group, 1);
    let revoked_leaf = group.members().last().unwrap();
    let revoked_key = revoked_leaf.signature_key;
    let revoked_index = revoked_leaf.index;
    let joined = welcome(&ana, &mut tablet, &mut group, 1);
    process(&mut tablet, &joined).unwrap();
    let direct = chat(&tablet);
    let revoked_key = revoked_key.as_slice().try_into().unwrap();
    tablet
        .save(|tx| {
            // The signed DELETE was confirmed; this is its last tree leaf.
            leaves::removal_prepare(tx, "revoked@cell.test", revoked_key)?;
            leaves::removal_confirm(tx, "revoked@cell.test", revoked_key)?;
            messages::insert(
                tx,
                &direct.id,
                messages::Message {
                    id: "queued".into(),
                    mine: true,
                    text: "waiting for the peer".into(),
                    at: 1,
                    state: State::Sending,
                    system: None,
                    sender: None,
                    reply_to: None,
                    forwarded: false,
                    edited_at: None,
                    edit_event: None,
                    retracted: false,
                    expires_at: None,
                    mentions_me: false,
                },
            )?;
            outbox::queue_message(tx, &direct.id, Some("queued"), b"queued", 1)
        })
        .unwrap();

    let ben_index = mls::leaves_of(&group, &ben.identity)[0];
    let departure = ana
        .mls
        .commit(
            &mut group,
            &Change {
                removes: vec![ben_index, revoked_index],
                ..Change::default()
            },
        )
        .unwrap();
    ana.mls.merge(&mut group).unwrap();
    let events = process(&mut tablet, &item(ItemKind::Commit, 2, departure.commit)).unwrap();
    assert!(events.contains(&Event::MembersChanged {
        chat_id: direct.id.clone(),
    }));
    assert!(events.contains(&Event::ChatsChanged));
    assert!(events.contains(&Event::DevicesChanged));
    assert_eq!(chat(&tablet).state, ChatState::Stranded);
    assert!(
        chats::by_peer(tablet.store.conn(), &ben.identity)
            .unwrap()
            .is_none()
    );
    let queued = messages::get(tablet.store.conn(), &direct.id, "queued")
        .unwrap()
        .unwrap();
    assert_eq!(queued.message.state, State::Failed);

    // Reopening requires processing the intervening commit too, not simply
    // reusing a Welcome on a chat whose local leaf was never removed.
    let rotation = ana.mls.commit(&mut group, &Change::default()).unwrap();
    ana.mls.merge(&mut group).unwrap();
    process(&mut tablet, &item(ItemKind::Commit, 3, rotation.commit)).unwrap();
    assert_eq!(chat(&tablet).state, ChatState::Stranded);

    let (package, _) = ben.mls.key_package(false).unwrap();
    let key_package = ana
        .mls
        .claimed_key_package(&package, &ben.identity)
        .unwrap();
    let readmission = ana
        .mls
        .commit(
            &mut group,
            &Change {
                adds: vec![(
                    key_package,
                    crate::tokens::key_package_ref(&package, "cell.test"),
                )],
                ..Change::default()
            },
        )
        .unwrap();
    ana.mls.merge(&mut group).unwrap();
    let reopened = process(&mut tablet, &item(ItemKind::Commit, 4, readmission.commit)).unwrap();
    assert!(reopened.contains(&Event::ChatsChanged));
    assert_eq!(cursor(&tablet).since, Some(4));
    let route = chats::by_peer(tablet.store.conn(), &ben.identity)
        .unwrap()
        .unwrap();
    assert_eq!(route.id, direct.id);
    let applied = tablet.mls.load_group(&route.mls_group_id).unwrap().unwrap();
    assert_eq!(applied.epoch(), group.epoch());
}

/// A direct chat stranded on a device that has also lost its MLS state: the
/// next Welcome must come from an own sibling or the peer, by a saved grant.
fn stranded_without_state() -> (Session, Session, chats::Chat, [TempDir; 3]) {
    let identity = SigningKey::from_bytes(&random());
    let (ana, a) = person_for("Ana", &identity);
    let (mut tablet, t) = person_for("Tablet", &identity);
    let (mut ben, b) = person("Ben");
    let mut group = ana.mls.create_group(None, "creator@cell.test").unwrap();
    let _ = welcome(&ana, &mut ben, &mut group, 1);
    let joined = welcome(&ana, &mut tablet, &mut group, 1);
    process(&mut tablet, &joined).unwrap();
    let ben_index = mls::leaves_of(&group, &ben.identity)[0];
    let departure = ana
        .mls
        .commit(
            &mut group,
            &Change {
                removes: vec![ben_index],
                ..Change::default()
            },
        )
        .unwrap();
    ana.mls.merge(&mut group).unwrap();
    process(&mut tablet, &item(ItemKind::Commit, 2, departure.commit)).unwrap();
    let direct = chat(&tablet);
    assert_eq!(direct.state, ChatState::Stranded);
    tablet
        .mls
        .load_group(&direct.mls_group_id)
        .unwrap()
        .unwrap()
        .delete(tablet.mls.storage())
        .unwrap();
    tablet.save(|_| Ok(())).unwrap();
    (tablet, ben, direct, [a, t, b])
}

#[test]
fn a_stranded_chat_reopens_only_by_a_welcome_from_the_granted_peer() {
    let (mut tablet, ben, direct, _dirs) = stranded_without_state();
    let (carol, _c) = person("Carol");
    let mut theirs = carol.mls.create_group(None, "carol@cell.test").unwrap();
    let stranger = welcome(&carol, &mut tablet, &mut theirs, 3);
    assert!(process(&mut tablet, &stranger).unwrap().is_empty());
    assert_eq!(chat(&tablet).state, ChatState::Stranded);
    assert_eq!(cursor(&tablet).since, Some(3));

    // The peer itself, before this device holds a usable grant from it.
    let mut fresh = ben.mls.create_group(None, "ben@cell.test").unwrap();
    let ungranted = welcome(&ben, &mut tablet, &mut fresh, 4);
    assert!(process(&mut tablet, &ungranted).unwrap().is_empty());
    assert_eq!(chat(&tablet).state, ChatState::Stranded);
    assert_eq!(cursor(&tablet).since, Some(4));

    tablet
        .store
        .conn()
        .execute(
            "UPDATE contacts SET reach = 'selector@cell.test/secret', reach_suspended = 0
             WHERE identity = ?1",
            [ben.identity.as_slice()],
        )
        .unwrap();
    let mut again = ben.mls.create_group(None, "ben@cell.test").unwrap();
    let granted = welcome(&ben, &mut tablet, &mut again, 5);
    assert!(!process(&mut tablet, &granted).unwrap().is_empty());
    let reopened = chat(&tablet);
    assert_eq!(reopened.id, direct.id);
    assert_eq!(reopened.state, ChatState::Active);
    assert!(
        timeline(&tablet, &direct.id)
            .iter()
            .any(|line| line.message.system == Some(System::Rejoined))
    );
}

/// What `DROP_REJOIN` leaves of a chat that waited for a restore room:
/// stranded, read-only, bound to a placeholder MLS id with no group.
fn strand_as_migrated(session: &Session, id: &str) {
    session
        .store
        .conn()
        .execute(
            "UPDATE chats SET state = 'stranded', can_post = 0, mls_group_id = x'00'
             WHERE id = ?1",
            [id],
        )
        .unwrap();
}

#[test]
fn a_direct_stranded_by_the_rejoin_removal_reopens_for_its_peer_and_posts() {
    let (mut tablet, ben, direct, _dirs) = stranded_without_state();
    strand_as_migrated(&tablet, &direct.id);
    let (carol, _c) = person("Carol");
    let mut theirs = carol.mls.create_group(None, "carol@cell.test").unwrap();
    let stranger = welcome(&carol, &mut tablet, &mut theirs, 3);
    assert!(process(&mut tablet, &stranger).unwrap().is_empty());
    let refused = chat(&tablet);
    assert_eq!(
        (refused.state, refused.can_post),
        (ChatState::Stranded, false)
    );

    tablet
        .store
        .conn()
        .execute(
            "UPDATE contacts SET reach = 'selector@cell.test/secret', reach_suspended = 0
             WHERE identity = ?1",
            [ben.identity.as_slice()],
        )
        .unwrap();
    let mut again = ben.mls.create_group(None, "ben@cell.test").unwrap();
    let granted = welcome(&ben, &mut tablet, &mut again, 4);
    assert!(!process(&mut tablet, &granted).unwrap().is_empty());
    let reopened = chat(&tablet);
    assert_eq!(reopened.id, direct.id);
    assert_eq!(
        (reopened.state, reopened.can_post),
        (ChatState::Active, true)
    );
}

#[test]
fn a_group_stranded_by_the_rejoin_removal_reopens_only_for_an_own_device() {
    let identity = SigningKey::from_bytes(&random());
    let (ana, _a) = person_for("Ana", &identity);
    let (mut tablet, _t) = person_for("Tablet", &identity);
    let (carol, _c) = person("Carol");
    tablet
        .store
        .conn()
        .execute(
            "INSERT INTO chats (id, mls_group_id, group_id, kind, created_at, updated_at)
             VALUES ('restored', x'01', ?1, 'group', 0, 0)",
            [GROUP],
        )
        .unwrap();
    strand_as_migrated(&tablet, "restored");
    let named = |by: &Session| {
        let state = GroupState::new("Restored", &by.identity, 3);
        by.mls
            .create_group(Some(&state), "creator@cell.test")
            .unwrap()
    };
    let stranger = welcome(&carol, &mut tablet, &mut named(&carol), 1);
    assert!(process(&mut tablet, &stranger).unwrap().is_empty());
    assert_eq!(chat(&tablet).state, ChatState::Stranded);

    let sibling = welcome(&ana, &mut tablet, &mut named(&ana), 2);
    assert!(!process(&mut tablet, &sibling).unwrap().is_empty());
    let reopened = chat(&tablet);
    assert_eq!(reopened.id, "restored");
    assert_eq!(
        (reopened.state, reopened.can_post),
        (ChatState::Active, true)
    );
}

#[test]
fn a_read_only_direct_that_was_never_stranded_posts_again_after_its_peer_welcome() {
    let (ana, _a) = person("Ana");
    let (mut ben, _b) = person("Ben");
    let mut group = ana.mls.create_group(None, "creator@cell.test").unwrap();
    let invite = welcome(&ana, &mut ben, &mut group, 1);
    process(&mut ben, &invite).unwrap();
    removal(&ana, &mut ben, &mut group);
    let id = chat(&ben).id;
    ben.store
        .conn()
        .execute("UPDATE chats SET can_post = 0 WHERE id = ?1", [&id])
        .unwrap();
    let removed = chat(&ben);
    assert_eq!(
        (removed.state, removed.can_post),
        (ChatState::Removed, false)
    );

    let again = welcome(&ana, &mut ben, &mut group, 5);
    assert!(!process(&mut ben, &again).unwrap().is_empty());
    let reopened = chat(&ben);
    assert_eq!(reopened.id, id);
    assert_eq!(
        (reopened.state, reopened.can_post),
        (ChatState::Active, true)
    );
}
