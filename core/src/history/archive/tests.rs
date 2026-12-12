//! Linked-device archive wire and size checks (ARCHITECTURE.md D12;
//! docs/guidelines/envelopes.md E2).

use super::*;
use crate::codec::b64url;

fn sample() -> Archive {
    Archive {
        v: VERSION,
        chats: vec![ArchivedChat {
            group_id: "abcdefghijklmnopqrstuvwxya@localhost:4181".to_owned(),
            messages: vec![
                ArchivedMessage {
                    id: b64url(&[1; 16]),
                    mine: false,
                    text: "López\n\tsaid \"hi\"".to_owned(),
                    at: 2,
                    expires_at: Some(2_002),
                    sender: Some(b64url(&[3; 32])),
                    reply_to: Some(b64url(&[2; 16])),
                    forwarded: false,
                    mentions_me: true,
                    edited_at: None,
                    edit_event: None,
                    retracted: false,
                },
                ArchivedMessage {
                    id: b64url(&[2; 16]),
                    mine: true,
                    text: "hello".to_owned(),
                    at: 1,
                    expires_at: None,
                    sender: None,
                    reply_to: None,
                    forwarded: true,
                    mentions_me: false,
                    edited_at: None,
                    edit_event: None,
                    retracted: false,
                },
            ],
        }],
        contacts: vec![SyncContact {
            identity_key: b64url(&[3; 32]),
            name: Some("López".to_owned()),
            handle_hint: None,
            reach_for_me: None,
            reach_generation: 0,
            grant_generation: 1,
            removed: false,
        }],
        blocks: vec![SyncBlock {
            identity_key: b64url(&[4; 32]),
            blocked: true,
            grant_generation: 1,
        }],
        settings: BTreeMap::new(),
    }
}

fn refused(archive: &Archive, reason: ArchiveError) -> Result<(), serde_json::Error> {
    assert_eq!(archive.encode().err().as_ref(), Some(&reason));
    let wire = serde_json::to_vec(archive)?;
    assert_eq!(Archive::decode(&wire).err(), Some(reason));
    Ok(())
}

#[test]
fn wrong_version_is_not_an_archive() -> Result<(), serde_json::Error> {
    let mut archive = sample();
    archive.v += 1;
    refused(&archive, ArchiveError::Version)
}

#[test]
fn malformed_or_nonportable_fields_reject_the_whole_archive() -> Result<(), serde_json::Error> {
    let mut archive = sample();
    let group_id = archive.chats[0].group_id.clone();
    archive.chats[0].group_id = format!("{group_id}/path");
    refused(&archive, ArchiveError::GroupId)?;
    let label = "a".repeat(63);
    archive.chats[0].group_id =
        format!("abcdefghijklmnopqrstuvwxya@{label}.{label}.{label}.{label}");
    refused(&archive, ArchiveError::GroupId)?;
    archive.chats[0].group_id = group_id;
    archive.chats.push(archive.chats[0].clone());
    refused(&archive, ArchiveError::DuplicateGroup)?;
    archive.chats.truncate(1);

    // The second message is bad even though the first was fully parsed.
    archive.chats[0].messages[1].id = "a local system row".to_owned();
    refused(&archive, ArchiveError::MessageId)?;
    archive.chats[0].messages[1].id = format!("{}B", "A".repeat(21));
    refused(&archive, ArchiveError::MessageId)?;
    archive.chats[0].messages[1].id = b64url(&[2; 16]);
    archive.chats[0].messages[1].reply_to = Some("not an envelope id".into());
    refused(&archive, ArchiveError::MessageId)?;
    archive.chats[0].messages[1].reply_to = None;
    archive.chats[0].messages[1].sender = Some(b64url(&[3; 31]));
    refused(&archive, ArchiveError::MessageSender)?;
    archive.chats[0].messages[1].sender = None;
    archive.chats[0].messages[1].at = u64::MAX;
    refused(&archive, ArchiveError::MessageTime)?;
    archive.chats[0].messages[1].at = 1;
    archive.chats[0].messages[1].expires_at = Some(u64::MAX);
    refused(&archive, ArchiveError::MessageTime)?;
    archive.chats[0].messages[1].expires_at = None;
    archive.chats[0].messages[1].edited_at = Some(2);
    refused(&archive, ArchiveError::MessageEdit)?;
    archive.chats[0].messages[1].edited_at = None;
    archive.chats[0].messages[1].text = "hello\u{202e} world".to_owned();
    refused(&archive, ArchiveError::MessageText)?;
    archive.chats[0].messages[1].text = "é".repeat(MAX_TEXT_BYTES / 2 + 1);
    refused(&archive, ArchiveError::MessageText)
}

#[test]
fn archive_round_trips_without_sorting_or_accepting_partial_json() -> Result<(), ArchiveError> {
    let archive = sample();
    let mut wire = archive.encode()?;
    assert!(Archive::decode(&wire)? == archive);
    wire.push(b'!');
    assert_eq!(Archive::decode(&wire).err(), Some(ArchiveError::Json));
    wire.truncate(wire.len() - 2);
    assert_eq!(Archive::decode(&wire).err(), Some(ArchiveError::Json));
    Ok(())
}

#[test]
fn archives_without_expiry_or_action_metadata_still_decode() -> Result<(), ArchiveError> {
    let archive = Archive::decode(
        br#"{
        "v":1,"chats":[{
            "group_id":"abcdefghijklmnopqrstuvwxya@localhost:4181",
            "messages":[{"id":"AQEBAQEBAQEBAQEBAQEBAQ","mine":false,
                         "text":"old message","at":2,"sender":null}]
        }],"contacts":[],"blocks":[],"settings":{}
        }"#,
    )?;
    let m = &archive.chats[0].messages[0];
    assert_eq!(m.expires_at, None);
    assert_eq!(m.reply_to, None);
    assert!(!m.forwarded);
    assert!(!m.mentions_me);
    assert_eq!(
        (m.edited_at, m.edit_event.as_deref(), m.retracted),
        (None, None, false)
    );
    Ok(())
}

#[test]
fn both_paths_budget_for_sealing_and_json_escaping() -> Result<(), ArchiveError> {
    let archive = sample();
    let wire = archive.encode()?;
    let plain = wire.len() as u64;
    let sealed = sealed_len(plain);
    assert!(sealed > plain);
    assert_eq!(archive.encode_bounded(sealed)?, wire);
    assert!(Archive::decode_bounded(&wire, sealed)? == archive);
    for limit in [plain, sealed - 1] {
        assert_eq!(
            archive.encode_bounded(limit).err(),
            Some(ArchiveError::TooLarge)
        );
        assert_eq!(
            Archive::decode_bounded(&wire, limit).err(),
            Some(ArchiveError::TooLarge)
        );
    }
    Ok(())
}

#[test]
fn cell_limit_includes_the_stream_header_tags_and_padme() {
    let last = 104_831_976;
    assert_eq!(max_plain_len(MAX_SEALED_BYTES), last);
    assert_eq!(sealed_len(last), 104_857_600);
    assert_eq!(sealed_len(last + 1), 106_954_752);
}
