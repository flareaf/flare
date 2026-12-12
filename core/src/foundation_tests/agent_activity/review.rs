//! A held file links the copy its agent sent the sponsor to open: only the
//! room's own agent, naming its own held send, with the same name, type and
//! size, in either arrival order (ARCHITECTURE.md §6; agents.md A1;
//! envelopes.md E2, E4).

use openmls::prelude::MlsGroup;
use serde_json::json;

use super::{items, post};
use crate::clock::unix_millis;
use crate::codec::{b64url, new_id};
use crate::content::{Attachment, Body, Envelope, Media};
use crate::credential::Kind;
use crate::foundation_tests::agent_conversation::{named, paired_with_roles};
use crate::foundation_tests::agent_host::ClaimedHost;
use crate::foundation_tests::agent_pairing::{active_group, join_direct};
use crate::foundation_tests::fixture::verified_peer;
use crate::foundation_tests::{Cell, Registered, Run};
use crate::outcome::{HeldReview, NeedsYouItem, Roles};
use crate::support::eventually;

const NAME: &str = "launch.pdf";
const TYPE: &str = "application/pdf";

fn draft(send_id: &str, target: &str, size: u64) -> Body {
    Body::HeldSend {
        send_id: send_id.into(),
        conversation: target.into(),
        content: json!({"kind":"file_draft","name":NAME,"media_type":TYPE,"size":size}),
    }
}

fn copy(home: &str, size: u64) -> Media {
    let key = b64url(&[7; 32]);
    Media {
        attachments: vec![Attachment {
            blob_id: format!("aaaaaaaaaaaaaaaaaaaaaaaaaa@{home}"),
            key: key.clone(),
            digest: key,
            size,
            media_type: TYPE.into(),
            name: Some(NAME.into()),
            width: None,
            height: None,
            duration_ms: None,
            waveform: None,
            thumbnail: None,
            alt: None,
            document: None,
            progressive_v1: None,
        }],
        caption: None,
        reply_to: None,
        forwarded: false,
        mentions: Vec::new(),
    }
}

async fn send(
    host: &ClaimedHost,
    delivery: &str,
    group: &mut MlsGroup,
    packet: Envelope,
) -> String {
    let bytes = host
        .mls
        .encrypt(group, &packet.to_bytes().unwrap())
        .unwrap();
    assert_eq!(host.token_send_status(delivery, bytes).await, 202);
    packet.id
}

fn reviewed(items: &[NeedsYouItem], id: &str) -> Option<Option<HeldReview>> {
    items.iter().find_map(|item| match item {
        NeedsYouItem::HeldSend {
            content: crate::outcome::HeldContent::Media { files, .. },
            review,
            ..
        } if files[0].size == id.len() as u64 * 100 => Some(review.clone()),
        _ => None,
    })
}

#[tokio::test]
async fn a_held_file_links_its_review_copy_only_from_the_same_agent_room() {
    let cell = Cell::start().await;
    let sponsor = Registered::original(&cell, "Ana", false).await;
    let peer = Registered::original(&cell, "Ben", false).await;
    let peer_id = verified_peer(&sponsor, &peer).await;
    let chat = named(&sponsor.core, &peer_id, "Release crew").await;
    let shared = super::delivery(&sponsor.core, &chat).await;
    let roles = Roles {
        read: true,
        send: true,
        send_files: true,
        ..Roles::default()
    };
    let host = paired_with_roles(&cell, &sponsor.core, vec![chat.clone()], roles).await;
    let worker = Run::start(&sponsor.core);
    let private = eventually("the sponsor's host room is admitted", || {
        active_group(&sponsor.core, &host.id)
    })
    .await;
    drop(worker);
    let mut group = join_direct(&host, &private).await;
    let sponsor_private = sponsor.chat(&private).await;
    let target = b64url(sponsor.group(&shared).await.group_id().as_slice());
    let home = private
        .split_once('@')
        .map(|(_, home)| home)
        .unwrap()
        .to_owned();
    let review = |send_id: &str, size| {
        Envelope::new(new_id(), unix_millis(), Body::Media(copy(&home, size))).reviewing(send_id)
    };

    // Each case's size names it: 100 bytes per character of its id.
    // The copy first, then its hold; the hold first, then its copy.
    let first_copy = send(&host, &private, &mut group, review("a", 100)).await;
    post(&host, &private, &mut group, draft("a", &target, 100)).await;
    post(&host, &private, &mut group, draft("bb", &target, 200)).await;
    let second_copy = send(&host, &private, &mut group, review("bb", 200)).await;
    // A copy one byte off, and a copy naming another hold, open nothing.
    post(&host, &private, &mut group, draft("ccc", &target, 300)).await;
    send(&host, &private, &mut group, review("ccc", 301)).await;
    post(&host, &private, &mut group, draft("dddd", &target, 400)).await;
    send(&host, &private, &mut group, review("elsewhere", 400)).await;
    // An older host sends no copy: metadata only.
    post(&host, &private, &mut group, draft("eeeee", &target, 500)).await;
    // A copy under the id of a file already stored is ignored as a
    // duplicate: the stored file, another blob, is no review copy.
    let mut other = copy(&home, 600);
    other.attachments[0].blob_id = format!("bbbbbbbbbbbbbbbbbbbbbbbbba@{home}");
    let taken = Envelope::new(new_id(), unix_millis(), Body::Media(other));
    let reused = Envelope::new(
        taken.id.clone(),
        unix_millis(),
        Body::Media(copy(&home, 600)),
    );
    send(&host, &private, &mut group, taken).await;
    send(&host, &private, &mut group, reused.reviewing("ffffff")).await;
    post(&host, &private, &mut group, draft("ffffff", &target, 600)).await;
    // Nor does a replay of an ordinary file, the very same one, that now
    // claims to be a review copy.
    let plain = Envelope::new(new_id(), unix_millis(), Body::Media(copy(&home, 700)));
    let replayed = Envelope::new(
        plain.id.clone(),
        unix_millis(),
        Body::Media(copy(&home, 700)),
    );
    send(&host, &private, &mut group, plain).await;
    send(&host, &private, &mut group, replayed.reviewing("ggggggg")).await;
    post(&host, &private, &mut group, draft("ggggggg", &target, 700)).await;
    sponsor.core.drain().await.unwrap();

    let listed = items(&sponsor.core).await;
    let link = |message_id: &str| {
        Some(Some(HeldReview {
            chat_id: sponsor_private.clone(),
            message_id: message_id.to_owned(),
        }))
    };
    assert_eq!(reviewed(&listed, "a"), link(&first_copy));
    assert_eq!(reviewed(&listed, "bb"), link(&second_copy));
    assert_eq!(reviewed(&listed, "ccc"), Some(None));
    assert_eq!(reviewed(&listed, "dddd"), Some(None));
    assert_eq!(reviewed(&listed, "eeeee"), Some(None));
    assert_eq!(reviewed(&listed, "ffffff"), Some(None));
    assert_eq!(reviewed(&listed, "ggggggg"), Some(None));
    // Only an agent's leaf makes a claim: a device's media in the room,
    // the sponsor's own included, never opens a hold.
    let media = copy(&home, 100);
    assert!(
        crate::agents::held::claim(Kind::Device, &[1; 32], "m", Some("a".into()), &media).is_none()
    );
    assert!(
        crate::agents::held::claim(Kind::Agent, &[1; 32], "m", Some("a".into()), &media).is_some()
    );
}
