//! A draft's picks are checked against its own source as the composer keeps
//! them, by UTF-16 offset (wireframe Q18; docs/guidelines/text.md T1, T3).

use super::{DraftMention, MAX_DRAFT_BYTES, byte_at, picked, well_formed};
use crate::outcome::MentionMarks;

fn pick(id: &str, name: &str, start: u32) -> DraftMention {
    DraftMention {
        id: id.into(),
        name: name.into(),
        start,
        marks: None,
    }
}

#[test]
fn a_pick_counts_only_where_its_name_still_stands() {
    // "👋" is two UTF-16 units: Sam's pick starts at unit 3, byte 5.
    let source = "👋 @Sam and @Samantha, @Ben's and@Ana @Zoë";
    assert_eq!(byte_at(source, 3), Some(5));
    assert_eq!(byte_at(source, 1), None, "inside a surrogate pair");
    let picks = [
        pick("sam", "Sam", 3),
        // Typed over into a longer name.
        pick("sam-2", "Sam", 12),
        pick("ben", "Ben", 23),
        // Not after whitespace.
        pick("ana", "Ana", 33),
        pick("zoe", "Zoë", 38),
        // Moved: the offset no longer holds the name.
        pick("moved", "Sam", 0),
        pick("past", "Sam", 400),
    ];
    assert_eq!(picked(source, &picks), ["sam", "ben", "zoe"]);
}

/// The same cases app/src/chats/mentions.test.ts holds `keepMentions` to,
/// which a direct send uses: a commit keeps exactly what it keeps.
#[test]
fn boundaries_match_the_composers_rule() {
    let sam = |start| [pick("sam", "Sam", start)];
    // U+FEFF is white space to the composer; U+0085 is not.
    assert_eq!(picked("\u{FEFF}@Sam", &sam(1)), ["sam"]);
    assert!(picked("\u{85}@Sam", &sam(1)).is_empty());
    // A trailing combining mark or variation selector runs into the name.
    assert!(picked("@Sam\u{301} hi", &sam(0)).is_empty());
    assert!(picked("@Sam\u{FE0F}", &sam(0)).is_empty());
    // A joiner, emoji or punctuation after it does not.
    assert_eq!(picked("@Sam\u{200D}", &sam(0)), ["sam"]);
    assert_eq!(picked("@Sam👋", &sam(0)), ["sam"]);
    assert_eq!(picked("@Sam's", &sam(0)), ["sam"]);
    assert!(picked("@Sam_2", &sam(0)).is_empty());
}

/// A pick with the exact marks a formatting command wrote against it
/// (composeFormat.test.ts's tracked wrap).
fn wrapped(start: u32, before: &str, after: &str) -> [DraftMention; 1] {
    [DraftMention {
        marks: Some(MentionMarks {
            before: before.into(),
            after: after.into(),
        }),
        ..pick("member-priya", "Priya Nair", start)
    }]
}

/// Recorded marks are stepped over only while they still stand exactly;
/// without them the strict boundary holds, so a typed mark ends a pick.
#[test]
fn only_recorded_marks_still_in_place_keep_a_wrapped_pick() {
    let kept = ["member-priya"];
    assert_eq!(
        picked("hey **@Priya Nair** look", &wrapped(6, "**", "**")),
        kept
    );
    assert_eq!(
        picked("hey _@Priya Nair_ look", &wrapped(5, "_", "_")),
        kept
    );
    assert_eq!(
        picked("hey `@Priya Nair` look", &wrapped(5, "`", "`")),
        kept
    );
    assert_eq!(
        picked("hey ~~@Priya Nair~~ look", &wrapped(6, "~~", "~~")),
        kept
    );
    assert_eq!(
        picked("hey **_@Priya Nair_**", &wrapped(7, "**_", "_**")),
        kept
    );
    // Unrecorded marks, typed or left after an edit, end the pick.
    let plain = [pick("member-priya", "Priya Nair", 6)];
    assert!(picked("hey **@Priya Nair** look", &plain).is_empty());
    let plain = [pick("member-priya", "Priya Nair", 4)];
    assert!(picked("hey @Priya Nair_ look", &plain).is_empty());
    // Recorded marks that no longer match drop it.
    assert!(picked("hey **@Priya Nair* look", &wrapped(6, "**", "**")).is_empty());
    assert!(picked("hey *@Priya Nair** look", &wrapped(5, "**", "**")).is_empty());
    // Marks never make a longer word its name or join a word before.
    assert!(picked("hey **@Priya Nair**x", &wrapped(6, "**", "**")).is_empty());
    assert!(picked("hey a**@Priya Nair**", &wrapped(7, "**", "**")).is_empty());
}

#[test]
fn recorded_marks_are_only_a_few_format_delimiters() {
    let source = "**@Sam**";
    let with = |before: &str, after: &str| {
        [DraftMention {
            marks: Some(MentionMarks {
                before: before.into(),
                after: after.into(),
            }),
            ..pick("sam", "Sam", 2)
        }]
    };
    assert!(well_formed(source, &with("**", "**"), None));
    assert!(!well_formed(source, &with("*****", ""), None));
    assert!(!well_formed(source, &with("<b>", ""), None));
}

#[test]
fn only_bounded_well_formed_picks_and_replies_are_kept() {
    let source = "hi @Sam";
    assert!(well_formed(source, &[pick("sam", "Sam", 3)], None));
    assert!(!well_formed(source, &[pick("sam", "Sam", 7)], None));
    assert!(!well_formed(source, &[pick("", "Sam", 3)], None));
    assert!(!well_formed(source, &[pick("sam", "", 3)], None));
    assert!(!well_formed(
        source,
        &[pick(&"x".repeat(129), "Sam", 3)],
        None
    ));
    let many: Vec<_> = (0..51)
        .map(|index| pick(&format!("m{index}"), "Sam", 3))
        .collect();
    assert!(!well_formed(source, &many, None));
    assert!(!well_formed(source, &[], Some("not an id")));
    assert!(well_formed(source, &[], None));
    // A draft may outgrow one message (8192 bytes) up to 1 MiB.
    assert_eq!(MAX_DRAFT_BYTES, 1_048_576);
}

#[test]
fn a_restored_draft_says_when_its_reply_is_gone() -> Result<(), crate::store::StoreError> {
    use crate::outcome::ChatKind;
    use crate::store::{Store, chats, drafts};
    let store = Store::open(std::path::Path::new(":memory:"), &[9; 32])?;
    let conn = store.conn();
    chats::insert(
        conn,
        &chats::NewChat {
            id: "room",
            group_id: Some("aaaaaaaaaaaaaaaaaaaaaaaaaf@localhost:4181"),
            mls_group_id: b"room",
            peer_identity: None,
            name_from_invite: None,
            kind: ChatKind::Group,
        },
        1,
    )?;
    let target = crate::codec::new_id();
    conn.execute(
        "INSERT INTO messages(rowid, chat_id, id, mine, text, at, state)
         VALUES (1, 'room', ?1, 1, 'quoted words', 100, 'sent')",
        [&target],
    )?;
    let fields = drafts::Fields {
        source: "a reply",
        text_format: None,
        mentions: &[],
        reply_to: Some(&target),
    };
    drafts::store(conn, "room", 0, Some(&fields))?;
    let chat = chats::by_id(conn, "room")?.ok_or(crate::store::StoreError::Db)?;
    let shown = super::view(conn, &chat)?;
    assert!(shown.reply_to.is_some() && !shown.reply_gone);
    conn.execute("DELETE FROM messages WHERE id = ?1", [&target])?;
    let gone = super::view(conn, &chat)?;
    // Only the fact: no quote and none of its words.
    assert!(gone.reply_to.is_none() && gone.reply_gone);
    assert_eq!(gone.text, "a reply");
    Ok(())
}
