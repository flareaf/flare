//! Fresh encryption for forwards and all-or-nothing agent restrictions
//! (ARCHITECTURE.md §6; docs/guidelines/envelopes.md E1, E4; text.md T2;
//! wireframe 9.5).

#[path = "agent.rs"]
mod agent;

use std::time::Duration;

use flare_core::Core;
use flare_core::outcome::{
    AttachmentState, Contacts, CreateGroup, ForwardMedia, ForwardTargets, GroupInfoResult,
    MessageState, Network, Roles, SetNetwork, SetPrivacy,
};

use rusqlite::OpenFlags;

use super::fixture::{
    FILE, PHOTO, Pair, Part, VIDEO, local_db, payload, saved_row, send_media, timeline,
    wait_attachment, wait_received,
};
use crate::support::people::{chat_named, connect, create_account};
use crate::support::{Device, eventually};

#[tokio::test]
async fn forwarded_media_reencrypts() {
    let pair = Pair::start().await;
    let third = Device::new(&pair.cell.addr);
    let cy = third.start();
    create_account(&cy.core, "Cy").await;
    // Cy caches the copy by itself only on a network it knows.
    assert_eq!(cy.core.set_network(Network::Wifi).await, SetNetwork::Ok);
    let (destination, cy_chat) = connect(&pair.ben, &cy).await;
    let core = &pair.ben.core;
    assert_eq!(core.set_network(Network::Cellular).await, SetNetwork::Ok);

    let bytes = payload(140 * 1024);
    let caption = "From this morning";
    let id = pair
        .send(&[Part::named("report.bin", FILE, &bytes)], caption)
        .await;
    let original = wait_received(core, &pair.to, &id).await;
    assert_eq!(original.attachments[0].state, AttachmentState::Remote);
    let original_row = saved_row(&pair.receiver, &pair.to, &id, 0);

    // Forward, not a separate tap, needs to fetch the remote-only source.
    let result = tokio::time::timeout(
        Duration::from_secs(15),
        core.forward_media(&pair.to, &id, std::slice::from_ref(&destination)),
    )
    .await
    .expect("forward fetches the missing source");
    assert_eq!(result, ForwardMedia::Queued { count: 1 });
    let copy = eventually("Cy receives and caches the forwarded file", || async {
        timeline(&cy.core, &cy_chat)
            .await
            .into_iter()
            .find(|message| {
                message.state == MessageState::Received
                    && message.text == caption
                    && message
                        .attachments
                        .first()
                        .is_some_and(|part| part.state == AttachmentState::Cached)
            })
    })
    .await;
    assert!(copy.forwarded);
    assert_ne!(copy.id, id);
    assert_eq!(copy.attachments[0].name.as_deref(), Some("report.bin"));
    assert_eq!(
        copy.sender
            .as_ref()
            .and_then(|sender| sender.name.as_deref()),
        Some("Ben"),
        "the recipient sees the forwarder"
    );
    let copy_row = saved_row(&third, &cy_chat, &copy.id, 0);
    assert_ne!(copy_row.digest, original_row.digest);
    assert_ne!(copy_row.blob_id, original_row.blob_id);
    let source = cy.core.media_source(&cy_chat, &copy.id, 0).await.unwrap();
    assert_eq!(source.read_range(0, source.plain_len - 1).unwrap(), bytes);
}

#[tokio::test]
async fn reordered_album_forwards_with_descriptions() {
    let pair = Pair::start().await;
    let third = Device::new(&pair.cell.addr);
    let cy = third.start();
    create_account(&cy.core, "Cy").await;
    let (destination, cy_chat) = connect(&pair.ben, &cy).await;
    let core = &pair.ben.core;
    let (second, clip, first) = (payload(40 * 1024), payload(50 * 1024), payload(60 * 1024));
    // The album as review left it: the second pick moved first, both named
    // the same, each keeping its own description.
    let caption = "One caption for three";
    let id = pair
        .send(
            &[
                Part::described("same.jpg", PHOTO, &second, "Second beach"),
                Part::named("clip.mp4", VIDEO, &clip),
                Part::described("same.jpg", PHOTO, &first, "First beach"),
            ],
            caption,
        )
        .await;
    let expected = [
        (Some("same.jpg"), Some("Second beach")),
        (Some("clip.mp4"), None),
        (Some("same.jpg"), Some("First beach")),
    ];
    let described = |message: &flare_core::outcome::Message| {
        message
            .attachments
            .iter()
            .map(|part| (part.name.clone(), part.alt.clone()))
            .collect::<Vec<_>>()
    };
    let owned = expected.map(|(name, alt)| (name.map(str::to_owned), alt.map(str::to_owned)));
    let original = wait_received(core, &pair.to, &id).await;
    assert_eq!(original.text, caption);
    assert_eq!(described(&original), owned);

    let result = tokio::time::timeout(
        Duration::from_secs(20),
        core.forward_media(&pair.to, &id, std::slice::from_ref(&destination)),
    )
    .await
    .expect("forward fetches every source");
    assert_eq!(result, ForwardMedia::Queued { count: 1 });
    let copy = eventually("Cy receives the forwarded album", || async {
        timeline(&cy.core, &cy_chat)
            .await
            .into_iter()
            .find(|message| message.state == MessageState::Received && message.forwarded)
    })
    .await;
    assert_eq!(copy.text, caption, "the caption travels once");
    assert_eq!(described(&copy), owned);
    for (index, bytes) in [&second, &clip, &first].into_iter().enumerate() {
        let at = index as u32;
        let (from, to) = (
            saved_row(&pair.receiver, &pair.to, &id, at),
            saved_row(&third, &cy_chat, &copy.id, at),
        );
        assert_ne!(to.blob_id, from.blob_id, "item {index} has a fresh blob");
        assert_ne!(to.digest, from.digest, "item {index} has a fresh key");
        // A video is never fetched on its own; ask for every file alike.
        cy.core.download_attachment(&cy_chat, &copy.id, at).await;
        wait_attachment(&cy.core, &cy_chat, &copy.id, index, AttachmentState::Cached).await;
        let source = cy.core.media_source(&cy_chat, &copy.id, at).await.unwrap();
        assert_eq!(&source.read_range(0, source.plain_len - 1).unwrap(), bytes);
    }

    // One missing original refuses the whole album, never a partial copy.
    local_db(&pair.receiver, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .execute(
            "UPDATE attachments SET state = 'gone' WHERE chat_id = ?1 AND message_id = ?2 AND idx = 1",
            (&pair.to, &id),
        )
        .unwrap();
    assert_eq!(
        core.forward_media(&pair.to, &id, std::slice::from_ref(&destination))
            .await,
        ForwardMedia::Gone
    );
    let forwarded = timeline(core, &destination)
        .await
        .into_iter()
        .filter(|message| message.forwarded)
        .count();
    assert_eq!(forwarded, 1, "the refused forward queued nothing");
}

#[tokio::test]
async fn forward_into_agent_chat_is_refused() {
    let pair = Pair::start().await;
    let core = &pair.ana.core;
    let ben_id = eventually("Ana can add Ben to groups", || async {
        let Contacts::Ok { contacts } = core.contacts().await else {
            return None;
        };
        contacts
            .into_iter()
            .find(|contact| contact.reachable && contact.name.as_deref() == Some("Ben"))
            .map(|contact| contact.id)
    })
    .await;
    let source = group(&pair, &ben_id, "People only", "forbid").await;
    let destination = group(&pair, &ben_id, "With software", "allow").await;
    let read = Roles {
        read: true,
        ..Roles::default()
    };
    agent::admit(&pair.cell.addr, core, &destination, read).await;
    let photo = payload(140 * 1024);
    let id = send_media(
        core,
        &source,
        &[Part::named("photo.jpg", PHOTO, &photo)],
        "Private photo",
    )
    .await;
    wait_attachment(core, &source, &id, 0, AttachmentState::Cached).await;
    let targets = core.forward_targets(&source, &id).await;
    let ForwardTargets::Ok { targets } = targets else {
        panic!("media source did not offer forward targets: {targets:?}");
    };
    assert!(
        targets
            .iter()
            .any(|target| target.chat.id == pair.from && target.allowed)
    );
    assert!(
        targets
            .iter()
            .any(|target| target.chat.id == destination && !target.allowed)
    );

    let result = core
        .forward_media(&source, &id, &[pair.from.clone(), destination.clone()])
        .await;
    assert_eq!(
        result,
        ForwardMedia::NotAllowed {
            chat_id: destination.clone()
        }
    );
    for chat in [&pair.from, &destination] {
        assert!(
            timeline(core, chat)
                .await
                .iter()
                .all(|message| !message.forwarded)
        );
    }
}

async fn group(pair: &Pair, member: &str, name: &str, policy: &str) -> String {
    let core: &Core = &pair.ana.core;
    assert_eq!(
        core.set_privacy("new_group_agents", policy).await,
        SetPrivacy::Ok
    );
    let outcome = core.create_group(name, &[member.to_owned()], false).await;
    let CreateGroup::Started { chat_id } = outcome else {
        panic!("could not create {name}: {outcome:?}");
    };
    eventually("both devices have installed the new group", || async {
        chat_named(&pair.ben.core, name).await?;
        matches!(core.group_info(&chat_id).await, GroupInfoResult::Ok { .. }).then_some(())
    })
    .await;
    chat_id
}
