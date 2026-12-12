//! A real non-sponsor leaf cannot spend a hold; an approved send is confirmed
//! only on a cell receipt (ARCHITECTURE.md §6; agents.md A1, A4; delivery.md D17).

use super::{Run, eventually};
use crate::Core;
use crate::agents::host::HostSend;
use crate::clock::{unix_millis, unix_seconds};
use crate::codec::new_id;
use crate::content::{Body, Envelope};
use crate::outcome::{Messages, NeedsYou, NeedsYouItem, Verdict, WithoutAsking};
use crate::store::outbox;
use crate::support::proxy::{BlobFault, Proxy};

pub(super) struct Rooms<'a> {
    pub sponsor: (&'a Core, &'a str),
    pub peer: (&'a Core, &'a str),
    pub host: (&'a Core, &'a str),
    pub group: &'a str,
}

pub(super) async fn prove(rooms: Rooms<'_>, relay: &Proxy) {
    let (host, host_chat) = rooms.host;
    let (sponsor, sponsor_chat) = rooms.sponsor;
    let (peer, peer_chat) = rooms.peer;
    let _worker = Run::start(host);
    eventually("host is live for a held group send", || async {
        host.host_preflight().await.ok()
    })
    .await;
    let cursor = host.host_cursor().await.unwrap();
    let Hold { wire, approval } = held(
        host,
        host_chat,
        sponsor,
        sponsor_chat,
        "Hold this until Ana sends it",
    )
    .await;

    // A valid MLS frame written by Ben in the target room, not a malformed
    // payload or a made-up authentication flag. His approval must do nothing.
    let packet = Envelope::new(
        new_id(),
        unix_millis(),
        Body::SendVerdict {
            send_id: wire.clone(),
            send: true,
        },
    );
    peer.with_session(|session| {
        session.save(|tx| outbox::queue_control(tx, peer_chat, &packet, unix_seconds()))
    })
    .await
    .unwrap();
    peer.flush().await.unwrap();
    {
        let _turn = host.inner.flush_lock.lock().await;
        host.drain().await.unwrap();
    }
    assert!(
        host.host_new_since(cursor, crate::agents::host::STDIO_CONSUMER)
            .await
            .unwrap()
            .0
            .iter()
            .all(|item| item.verdict.is_none())
    );
    assert!(
        matches!(sponsor.messages(sponsor_chat, None, None).await, Messages::Ok { messages,.. }
        if messages.iter().all(|row| row.text != "Hold this until Ana sends it"))
    );

    let route = format!("POST /v1/groups/{}/messages ", rooms.group);
    relay.fault(
        &route,
        BlobFault::Refuse {
            status: 403,
            code: "agent_not_for_group",
            retry_after: None,
            after_forward: false,
        },
    );
    assert_eq!(
        sponsor.approve_send(&approval, WithoutAsking::NotYet).await,
        Verdict::Sent
    );
    sponsor.flush().await.unwrap();
    eventually("sponsor's approved send is refused by the cell", || async {
        host.host_new_since(cursor, crate::agents::host::STDIO_CONSUMER)
            .await
            .ok()?
            .0
            .into_iter()
            .any(|row| row.verdict == Some((wire.clone(), false)))
            .then_some(())
    })
    .await;
    peer.drain().await.unwrap();
    assert!(
        matches!(peer.messages(peer_chat, None, None).await, Messages::Ok { messages,.. }
        if messages.iter().all(|row| row.text != "Hold this until Ana sends it"))
    );
    assert!(host.host_preflight().await.is_ok());
}

struct Hold {
    wire: String,
    approval: String,
}

async fn held(host: &Core, chat: &str, sponsor: &Core, target: &str, text: &str) -> Hold {
    let HostSend::Held { send_id: wire } = host.host_send(chat, text, None).await else {
        panic!("ordinary group must hold");
    };
    let approval = eventually("sponsor can see the exact pending group send", || async {
        sponsor.drain().await.unwrap();
        let NeedsYou::List { items } = sponsor.needs_you().await else {
            return None;
        };
        items.into_iter().find_map(|item| match item {
            NeedsYouItem::HeldSend {
                send_id,
                chat_id,
                content: crate::outcome::HeldContent::Text { body, .. },
                ..
            } if chat_id == target && body == text => Some(send_id),
            _ => None,
        })
    })
    .await;
    Hold { wire, approval }
}
