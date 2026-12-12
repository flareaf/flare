//! Preview authority at the actual MLS seal, including a leaving chat and
//! immutable replay bytes (docs/guidelines/release.md R9; delivery.md D15–D17; envelopes E11).

#![allow(clippy::expect_used, clippy::panic)]

use super::*;
use crate::content::{Body as Content, Envelope};
use crate::mls::GroupState;
use crate::net::CellAddr;
use crate::outcome::ChatKind;
use crate::previews::snapshot::LinkPreview;
use crate::store::{Store, account};
use crate::vault::Vault;

fn fixture() -> (Session, i64, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("directory");
    let vault = Vault::generate();
    let store = Store::open(&dir.path().join("account.db"), &vault.store_key).expect("store");
    account::insert(store.conn(), "Sender", "cell.test", 1).expect("account");
    let mut session = Session::fresh(
        &vault,
        store,
        CellAddr::https("cell.test"),
        Default::default(),
    )
    .expect("session");
    let state = GroupState::new("Room", &session.identity, 20);
    let group = session
        .mls
        .create_group(Some(&state), "owner@cell.test")
        .expect("group");
    let url = "https://news.flare-fixture.net/today";
    let mut envelope = Envelope::new(
        "message".into(),
        1,
        Content::Text {
            body: url.into(),
            reply_to: None,
            forwarded: false,
            mentions: Vec::new(),
        },
    );
    envelope.link_preview = Some(LinkPreview {
        v: 1,
        url: url.into(),
        occurrence: 0,
        title: Some("Page".into()),
        description: None,
        image: None,
    });
    session
        .save(|tx| {
            chats::insert(
                tx,
                &chats::NewChat {
                    id: "room",
                    mls_group_id: group.group_id().as_slice(),
                    group_id: Some("group@cell.test"),
                    peer_identity: None,
                    name_from_invite: None,
                    kind: ChatKind::Group,
                },
                1,
            )?;
            chats::set_state(tx, "room", crate::store::chats::ChatState::Leaving)?;
            outbox::queue_message(tx, "room", None, &envelope.to_bytes().expect("wire"), 1)?;
            Ok(())
        })
        .expect("queue");
    let seq = session
        .store
        .conn()
        .query_row("SELECT seq FROM outbox", [], |row| row.get(0))
        .expect("entry");
    (session, seq, dir)
}

#[test]
fn leaving_chat_still_requests_the_offer_at_the_actual_seal() {
    let (mut session, seq, _dir) = fixture();
    let calls = crate::calls::Calls::default();
    assert!(matches!(
        prepare(
            &mut session,
            seq,
            2,
            usize::MAX,
            true,
            (&calls, true),
            (None, true)
        )
        .expect("prepare"),
        Prepared::NeedsPreviewOffer(_)
    ));
    assert!(
        outbox::get(session.store.conn(), seq)
            .expect("entry")
            .expect("queued")
            .body
            .is_none()
    );
    assert!(matches!(
        prepare(
            &mut session,
            seq,
            2,
            usize::MAX,
            true,
            (&calls, true),
            (Some(false), true)
        )
        .expect("seal"),
        Prepared::Ready(_)
    ));
    let entry = outbox::get(session.store.conn(), seq)
        .expect("entry")
        .expect("queued");
    assert!(entry.body.is_some());
    let text = Envelope::from_bytes(entry.plaintext.as_deref().expect("plaintext")).expect("text");
    assert!(text.link_preview.is_none());
    assert!(
        matches!(text.body, Content::Text { body, .. } if body == "https://news.flare-fixture.net/today")
    );
}

#[test]
fn sealed_replay_never_probes_or_rewrites_the_frame() {
    let (mut session, seq, _dir) = fixture();
    let calls = crate::calls::Calls::default();
    assert!(matches!(
        prepare(
            &mut session,
            seq,
            2,
            usize::MAX,
            true,
            (&calls, true),
            (Some(true), true)
        )
        .expect("seal"),
        Prepared::Ready(_)
    ));
    let before = outbox::get(session.store.conn(), seq)
        .expect("entry")
        .expect("queued");
    assert!(matches!(
        prepare(
            &mut session,
            seq,
            2,
            usize::MAX,
            false,
            (&calls, true),
            (None, false)
        )
        .expect("replay"),
        Prepared::Ready(_)
    ));
    let after = outbox::get(session.store.conn(), seq)
        .expect("entry")
        .expect("queued");
    assert_eq!(before.body, after.body);
    assert_eq!(before.token, after.token);
    assert_eq!(before.key, after.key);
    assert_eq!(before.plaintext, after.plaintext);
}
