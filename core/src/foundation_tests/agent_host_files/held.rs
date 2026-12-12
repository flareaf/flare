//! A held file is announced only once the cell accepted its review copy; a
//! refused copy, a review upload that ends for good and media turning off
//! each end the hold with the host's own receipt, leaving no staged file
//! (ARCHITECTURE.md §6; agents.md A1; envelopes.md E2; delivery.md D11–D17).

use super::{Rig, file};
use crate::agents::host::HostSend;
use crate::outcome::{NeedsYouItem, RemoveAgents, Roles, ServerInfo};
use crate::store::chats;
use crate::support::eventually;
use crate::support::proxy::BlobFault;

#[tokio::test]
async fn a_held_file_is_announced_only_once_its_review_copy_is_accepted() {
    let rig = Rig::start(
        Roles {
            read: true,
            send: true,
            send_files: true,
            ..Roles::default()
        },
        true,
    )
    .await;
    let group = rig.group.clone().unwrap();
    let delivery = rig.private.0.clone();

    // The cell refuses the review copy and would take the smaller hold.
    rig.proxy.fault(
        &format!("POST /v1/groups/{delivery}/messages "),
        BlobFault::Refuse {
            status: 413,
            code: "message_too_large",
            retry_after: None,
            after_forward: false,
        },
    );
    let HostSend::Held { send_id: refused } = rig
        .host
        .host_file_send(&group, file(b"a refused copy"))
        .await
    else {
        panic!("a group file is held");
    };
    let outcome = eventually("the refused copy's receipt", || rig.receipt(&refused)).await;
    assert!(!outcome);
    assert!(rig.held_sends().await.is_empty());

    // The copy is accepted, its announcement refused: no prompt can come,
    // so the hold ends and its agent is told.
    let posts = format!("POST /v1/groups/{delivery}/messages ");
    rig.proxy.fault(&posts, BlobFault::Pass);
    rig.proxy.fault(
        &posts,
        BlobFault::Refuse {
            status: 413,
            code: "message_too_large",
            retry_after: None,
            after_forward: false,
        },
    );
    let HostSend::Held {
        send_id: unannounced,
    } = rig
        .host
        .host_file_send(&group, file(b"an unannounced copy"))
        .await
    else {
        panic!("a group file is held");
    };
    let outcome = eventually("the unannounced hold's receipt", || {
        rig.receipt(&unannounced)
    })
    .await;
    assert!(!outcome);
    assert!(rig.held_sends().await.is_empty());

    // The review copy's reservation ends for good): its agent is told.
    rig.proxy.fault(
        "POST /v1/blobs ",
        BlobFault::Refuse {
            status: 410,
            code: "gone",
            retry_after: None,
            after_forward: false,
        },
    );
    let HostSend::Held { send_id: gone } = rig
        .host
        .host_file_send(&group, file(b"a copy never stored"))
        .await
    else {
        panic!("a group file is held");
    };
    let outcome = eventually("the failed upload's receipt", || rig.receipt(&gone)).await;
    assert!(!outcome);
    assert!(rig.held_sends().await.is_empty());

    // Accepted, the copy is announced with it, linked.
    let HostSend::Held { send_id: shown } = rig
        .host
        .host_file_send(&group, file(b"exactly this file"))
        .await
    else {
        panic!("a group file is held");
    };
    eventually("the sponsor opens the copy", || async {
        rig.held_sends()
            .await
            .iter()
            .any(|item| {
                matches!(
                    item,
                    NeedsYouItem::HeldSend {
                        review: Some(_),
                        ..
                    }
                )
            })
            .then_some(())
    })
    .await;
    assert_eq!(rig.receipt(&shown).await, None);

    // Media turns off after the hold: it is settled and its file removed.
    let mut info = rig.host.cached_server_info();
    if let ServerInfo::Known { media, .. } = &mut info {
        *media = false;
    }
    rig.host.describe_home_as(info.clone());
    let outcome = eventually("media off ends the hold", || rig.receipt(&shown)).await;
    assert!(!outcome);
    eventually("no staged file is left", || async {
        (rig.staged() == 0).then_some(())
    })
    .await;

    // Media back on: a held file whose conversation the agent is removed
    // from ends too, its agent told, its staged file gone.
    if let ServerInfo::Known { media, .. } = &mut info {
        *media = true;
    }
    rig.host.describe_home_as(info);
    let before = rig.held_sends().await.len();
    let HostSend::Held { send_id: orphaned } = rig
        .host
        .host_file_send(&group, file(b"a room soon left"))
        .await
    else {
        panic!("a group file is held");
    };
    eventually("the hold is announced", || async {
        (rig.held_sends().await.len() > before).then_some(())
    })
    .await;
    let (shared, me) = rig
        .host
        .with_session(|s| {
            let chat = chats::by_id(s.store.conn(), &group)?.unwrap();
            Ok((chat.group_id.unwrap(), s.me()))
        })
        .await
        .unwrap();
    let sponsor_group = rig.sponsor.chat(&shared).await;
    let removal = rig
        .sponsor
        .core
        .remove_agents(&sponsor_group, &[crate::member_id(&me)])
        .await;
    assert!(matches!(
        removal,
        RemoveAgents::Removed | RemoveAgents::Queued
    ));
    rig.sponsor.core.flush().await.unwrap();
    let outcome = eventually("removal ends the hold", || rig.receipt(&orphaned)).await;
    assert!(!outcome);
    eventually("no staged file is left", || async {
        (rig.staged() == 0).then_some(())
    })
    .await;
}
