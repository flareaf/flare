//! Only the authenticated peer can update a person's reach (keys.md K7;
//! delivery.md D2; envelopes.md E1, E4).

use super::*;

#[test]
fn only_valid_reach_from_the_person_chat_peer_is_applied() {
    let (ana, _a) = person("Ana");
    let (mut ben, _b) = person("Ben");
    let mut group = ana.mls.create_group(None, "creator@cell.test").unwrap();
    let invite = welcome(&ana, &mut ben, &mut group, 1);
    process(&mut ben, &invite).unwrap();
    let id = crate::member_id(&ana.identity);
    let token = |session: &Session| {
        session
            .store
            .conn()
            .query_row("SELECT reach FROM contacts WHERE id = ?1", [&id], |row| {
                row.get::<_, Option<String>>(0)
            })
            .unwrap()
    };
    let mut reach = |seq, text: &str| {
        let bytes = Envelope::new(
            format!("reach-{seq}"),
            1,
            Content::Reach {
                contact_token: text.into(),
                generation: 0,
            },
        )
        .to_bytes()
        .unwrap();
        item(
            ItemKind::Message,
            seq,
            ana.mls.encrypt(&mut group, &bytes).unwrap(),
        )
    };
    for (seq, bad) in [(2, "invalid"), (3, "foreign@other.test/secret")] {
        assert!(process(&mut ben, &reach(seq, bad)).unwrap().is_empty());
        assert_eq!(cursor(&ben).since, Some(seq));
        assert!(token(&ben).is_none());
    }
    let valid = "selector@cell.test/secret";
    assert_eq!(
        process(&mut ben, &reach(4, valid)).unwrap(),
        [Event::ChatsChanged]
    );
    assert_eq!(cursor(&ben).since, Some(4));
    assert!(token(&ben).is_some_and(|text| text == valid));

    // An MLS sender with no matching person-chat peer is not entitled to
    // update the contact, even with a valid token for this cell.
    ben.store
        .conn()
        .execute("UPDATE chats SET peer_identity = NULL", [])
        .unwrap();
    assert!(
        process(&mut ben, &reach(5, "replacement@cell.test/secret"))
            .unwrap()
            .is_empty()
    );
    assert_eq!(cursor(&ben).since, Some(5));
    assert!(token(&ben).is_some_and(|text| text == valid));
}
