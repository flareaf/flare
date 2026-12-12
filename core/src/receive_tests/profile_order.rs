//! A late readmission snapshot must not undo a name edit (D5, §7; E1, E4).

use super::*;
use crate::codec::new_id;

#[test]
fn a_late_profile_snapshot_cannot_overwrite_a_name_edit() {
    let (ana, _a) = person("Ana");
    let (mut ben, _b) = person("Ben");
    let mut group = ana.mls.create_group(None, "creator@cell.test").unwrap();
    let invite = welcome(&ana, &mut ben, &mut group, 1);
    process(&mut ben, &invite).unwrap();
    for (seq, at, versioned, name, expected) in [
        (2, 10, false, "Ana", "Ana"),
        (3, 20, true, "Ana B", "Ana B"),
        (4, 30, false, "Ana", "Ana B"),
        (5, 15, true, "Ana Earlier", "Ana B"),
        (6, 40, true, "Ana C", "Ana C"),
    ] {
        let bytes = Envelope::new(
            new_id(),
            at,
            Content::Profile(crate::content::Profile {
                name: name.into(),
                versioned,
                photo: None,
                photo_stamp: None,
            }),
        )
        .to_bytes()
        .unwrap();
        let delivery = item(
            ItemKind::Message,
            seq,
            ana.mls.encrypt(&mut group, &bytes).unwrap(),
        );
        process(&mut ben, &delivery).unwrap();
        assert_eq!(chat(&ben).name.as_deref(), Some(expected));
        let contact =
            crate::store::contacts::by_id(ben.store.conn(), &crate::member_id(&ana.identity))
                .unwrap()
                .unwrap();
        assert_eq!(contact.name.as_deref(), Some(expected));
        assert_eq!(cursor(&ben).since, Some(seq));
    }
}
